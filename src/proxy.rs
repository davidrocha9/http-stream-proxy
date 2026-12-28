use crate::error::ProxyError;
use crate::state::{AppConfig, AppState};
use crate::sync::SyncState;
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use std::future::Future;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{RwLock, broadcast};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug)]
struct TranscodeMode {
    audio_to_aac: bool,
    video_to_h264: bool,
}

impl TranscodeMode {
    fn passthrough() -> Self {
        Self {
            audio_to_aac: false,
            video_to_h264: false,
        }
    }

    fn is_enabled(self) -> bool {
        self.audio_to_aac || self.video_to_h264
    }
}

fn transcode_mode_for_channel(config: &AppConfig, title: &str) -> TranscodeMode {
    let lowered = title.to_ascii_lowercase();
    let is_full_hd =
        lowered.contains("full hd") || lowered.contains("fhd") || lowered.contains("1080");

    if !is_full_hd {
        return TranscodeMode::passthrough();
    }

    TranscodeMode {
        audio_to_aac: config.transcode_full_hd_audio_to_aac,
        video_to_h264: config.transcode_full_hd_video_to_h264,
    }
}

fn stream_key(url: &str, mode: TranscodeMode) -> String {
    format!(
        "{}:a{}:v{}",
        url,
        if mode.audio_to_aac { 1 } else { 0 },
        if mode.video_to_h264 { 1 } else { 0 }
    )
}

const MPEG_TS_PACKET_BYTES: usize = 188;
const PRODUCER_IDLE_GRACE: Duration = Duration::from_millis(250);
/// A preview holds the lifecycle lock while connecting, so it gives up early.
const PREVIEW_START_TIMEOUT: Duration = Duration::from_secs(5);

fn aligned_passthrough_chunk_bytes(configured: usize) -> usize {
    configured.max(MPEG_TS_PACKET_BYTES) / MPEG_TS_PACKET_BYTES * MPEG_TS_PACKET_BYTES
}

struct PassthroughChunker {
    buffer: BytesMut,
    chunk_bytes: usize,
}

impl PassthroughChunker {
    fn new(configured_chunk_bytes: usize) -> Self {
        let chunk_bytes = aligned_passthrough_chunk_bytes(configured_chunk_bytes);
        Self {
            buffer: BytesMut::with_capacity(chunk_bytes),
            chunk_bytes,
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Vec<Bytes> {
        self.buffer.extend_from_slice(bytes);
        let mut chunks = Vec::with_capacity(self.buffer.len() / self.chunk_bytes);
        while self.buffer.len() >= self.chunk_bytes {
            chunks.push(self.buffer.split_to(self.chunk_bytes).freeze());
        }
        chunks
    }

    fn flush_partial(&mut self) -> Option<Bytes> {
        let aligned_bytes = self.buffer.len() / MPEG_TS_PACKET_BYTES * MPEG_TS_PACKET_BYTES;
        (aligned_bytes > 0).then(|| self.buffer.split_to(aligned_bytes).freeze())
    }

    fn finish(&mut self) -> Option<Bytes> {
        (!self.buffer.is_empty()).then(|| self.buffer.split().freeze())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct StreamChunk {
    generation: u64,
    bytes: Bytes,
}

struct StreamTask {
    key: String,
    prewarm: bool,
    generation: u64,
    token: CancellationToken,
}

fn task_is_current(
    current_generation: &AtomicU64,
    generation: u64,
    token: &CancellationToken,
) -> bool {
    !token.is_cancelled() && current_generation.load(Ordering::Acquire) == generation
}

/// Counts playback requests waiting for the lifecycle lock.
struct PlayWaiting(Arc<AtomicUsize>);

impl PlayWaiting {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count.clone())
    }
}

impl Drop for PlayWaiting {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
pub struct UpstreamManager {
    pub stream_url: Arc<RwLock<Option<String>>>,
    pub stream_title: Arc<RwLock<Option<String>>>,

    /*
     * This is static throughout the application's lifetime
     * By keeping it static, consumers that subscribe to it will change streams
     * seamlessly
     */
    pub(crate) sender: broadcast::Sender<StreamChunk>,

    /*
     * we can only have ONE concurrent upstream connection at any time
     * so let's just have one single http client that can then easily be configured
     * e.g.: timeouts, headers, retries, etc
     */
    pub client: reqwest::Client,

    /*
     * We lock the `run` method so that we're not interleaving upstream connections
     */
    lock: Arc<tokio::sync::Mutex<()>>,

    // Cancellation token to signal the active upstream task to stop
    // When switching channels, we cancel the old task before starting the new one
    cancel_token: Arc<RwLock<CancellationToken>>,

    // Active stream identity (URL + transcode mode) to avoid unnecessary restarts.
    stream_key: Arc<RwLock<Option<String>>>,

    // Tags chunks so newly attached receivers can reject bytes from the prior channel.
    generation: Arc<AtomicU64>,

    // The active stream only exists for a browse preview: playback may replace it.
    previewing: Arc<AtomicBool>,

    // Lets playback interrupt a preview that is still connecting. A preview
    // stores its token and then checks `play_waiting`; playback counts itself
    // and then cancels the token, so one of them always sees the other.
    play_waiting: Arc<AtomicUsize>,
    preview_start: Arc<Mutex<CancellationToken>>,
}

impl UpstreamManager {
    pub(crate) fn channel(capacity: usize) -> broadcast::Sender<StreamChunk> {
        broadcast::channel(capacity).0
    }

    pub(crate) fn new(sender: broadcast::Sender<StreamChunk>) -> Self {
        Self {
            sender,
            stream_url: Arc::new(RwLock::new(None)),
            stream_title: Arc::new(RwLock::new(None)),
            client: reqwest::Client::new(),
            lock: Arc::new(tokio::sync::Mutex::new(())),
            cancel_token: Arc::new(RwLock::new(CancellationToken::new())),
            stream_key: Arc::new(RwLock::new(None)),
            generation: Arc::new(AtomicU64::new(0)),
            previewing: Arc::new(AtomicBool::new(false)),
            play_waiting: Arc::new(AtomicUsize::new(0)),
            preview_start: Arc::new(Mutex::new(CancellationToken::new())),
        }
    }

    // The caller must hold `lock` so a same-key replacement cannot be cleared by
    // the producer it superseded.
    async fn clear_if_active(&self, key: &str, generation: u64) {
        if self.generation.load(Ordering::Acquire) != generation
            || self.stream_key.read().await.as_deref() != Some(key)
        {
            return;
        }

        *self.stream_key.write().await = None;
        *self.stream_url.write().await = None;
        *self.stream_title.write().await = None;
    }

    async fn clear_task_if_active(&self, key: &str, generation: u64) {
        let _guard = self.lock.lock().await;
        self.clear_if_active(key, generation).await;
    }

    async fn finish_passthrough_at_eof(
        &self,
        key: &str,
        chunker: &mut PassthroughChunker,
        generation: u64,
        sender: &broadcast::Sender<StreamChunk>,
    ) -> bool {
        // The caller cancels its token before awaiting this lock, fencing new
        // same-key attachments. Generation transitions happen under this lock,
        // making residual publication and active-state clearing one decision.
        let _guard = self.lock.lock().await;
        if self.generation.load(Ordering::Acquire) != generation
            || self.stream_key.read().await.as_deref() != Some(key)
        {
            return false;
        }

        let published = chunker
            .finish()
            .is_some_and(|bytes| sender.send(StreamChunk { generation, bytes }).is_ok());
        self.clear_if_active(key, generation).await;
        published
    }

    async fn retire_after_idle_grace<F>(
        &self,
        key: &str,
        generation: u64,
        token: &CancellationToken,
        sender: &broadcast::Sender<StreamChunk>,
        grace: F,
    ) -> bool
    where
        F: Future<Output = ()> + Send,
    {
        tokio::select! {
            biased;
            _ = token.cancelled() => return true,
            _ = grace => {}
        }

        // Commit retirement under the same lock used by `run`. An attachment
        // subscribing during the grace wins the recheck; one subscribing after
        // this recheck waits for the inactive state and starts a new producer.
        let _guard = tokio::select! {
            biased;
            _ = token.cancelled() => return true,
            guard = self.lock.lock() => guard,
        };

        if !task_is_current(&self.generation, generation, token) {
            return true;
        }
        if sender.receiver_count() > 0 {
            return false;
        }

        token.cancel();
        self.clear_if_active(key, generation).await;
        true
    }

    pub fn is_previewing(&self) -> bool {
        self.previewing.load(Ordering::Acquire)
    }

    // Cancel any active upstream connection
    async fn cancel_active(&self) {
        let token = self.cancel_token.read().await;
        token.cancel();
    }

    pub async fn run(
        &self,
        title: String,
        url: String,
        prewarm: bool,
        config: AppConfig,
        abandoned: CancellationToken,
    ) -> Result<u64, ProxyError> {
        let waiting = PlayWaiting::new(&self.play_waiting);
        self.preview_start.lock().unwrap().cancel();
        let _guard = tokio::select! {
            biased;
            _ = abandoned.cancelled() => return Err(ProxyError::Superseded),
            guard = self.lock.lock() => guard,
        };
        drop(waiting);
        self.previewing.store(false, Ordering::Release);
        self.start_unless(title, url, prewarm, config, abandoned.cancelled())
            .await
    }

    /// Start a browse preview, or refuse. Never interrupts playback, whether
    /// shared through sync or requested directly, nor another viewer's preview.
    async fn run_preview(
        &self,
        title: String,
        url: String,
        config: AppConfig,
        sync_state: &RwLock<SyncState>,
        abandoned: CancellationToken,
    ) -> Result<(broadcast::Receiver<StreamChunk>, u64), ProxyError> {
        let _guard = tokio::select! {
            biased;
            _ = abandoned.cancelled() => return Err(ProxyError::Superseded),
            guard = self.lock.lock() => guard,
        };
        let interrupted = CancellationToken::new();
        *self.preview_start.lock().unwrap() = interrupted.clone();
        if self.play_waiting.load(Ordering::SeqCst) > 0
            || sync_state.read().await.active_channel_url.is_some()
        {
            return Err(ProxyError::PreviewBusy);
        }

        let key = stream_key(&url, transcode_mode_for_channel(&config, &title));
        let active_key = self.stream_key.read().await.clone();
        let active = active_key.is_some() && !self.cancel_token.read().await.is_cancelled();
        let joins = active && active_key.as_deref() == Some(key.as_str());
        if active
            && !joins
            && (!self.previewing.load(Ordering::Acquire) || self.sender.receiver_count() > 0)
        {
            return Err(ProxyError::PreviewBusy);
        }
        if !joins {
            self.previewing.store(true, Ordering::Release);
        }

        // Subscribed only now: an earlier receiver would count as a viewer above.
        let rx = self.sender.subscribe();
        let stop = async {
            tokio::select! {
                _ = interrupted.cancelled() => {}
                _ = abandoned.cancelled() => {}
                _ = tokio::time::sleep(PREVIEW_START_TIMEOUT) => {}
            }
        };
        let generation = self.start_unless(title, url, false, config, stop).await?;
        Ok((rx, generation))
    }

    /// Start under the lifecycle lock. Stopping midway leaves nothing active, so
    /// a later request for the same channel never joins a producer that isn't there.
    async fn start_unless(
        &self,
        title: String,
        url: String,
        prewarm: bool,
        config: AppConfig,
        stop: impl Future<Output = ()> + Send,
    ) -> Result<u64, ProxyError> {
        let key = stream_key(&url, transcode_mode_for_channel(&config, &title));
        let before = self.generation.load(Ordering::Acquire);
        tokio::select! {
            biased;
            _ = stop => {
                // Unchanged means nothing was started: whatever is active belongs
                // to somebody else.
                let generation = self.generation.load(Ordering::Acquire);
                if generation != before {
                    self.cancel_active().await;
                    self.clear_if_active(&key, generation).await;
                }
                Err(ProxyError::Superseded)
            }
            result = self.start_locked(title, url, prewarm, config) => result,
        }
    }

    // The caller must hold `lock`.
    async fn start_locked(
        &self,
        title: String,
        url: String,
        prewarm: bool,
        config: AppConfig,
    ) -> Result<u64, ProxyError> {
        let mode = transcode_mode_for_channel(&config, &title);
        let key = stream_key(&url, mode);

        // Check if we're already streaming this exact source/mode. A producer
        // committed to shutdown cancels its token before clearing active state,
        // so a new receiver cannot attach to a task that is about to disappear.
        if self.stream_key.read().await.as_deref() == Some(key.as_str())
            && !self.cancel_token.read().await.is_cancelled()
        {
            return Ok(self.generation.load(Ordering::Acquire));
        }

        // Advance the generation before cancellation so the old producer is fenced
        // from publishing any more bytes while the new upstream starts.
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.cancel_active().await;

        // Create a new cancellation token for this connection
        let new_token = CancellationToken::new();
        let task_token = new_token.clone();
        {
            let mut token = self.cancel_token.write().await;
            *token = new_token;
        }

        {
            let mut stream_key = self.stream_key.write().await;
            *stream_key = Some(key.clone());
        }
        {
            let mut stream_url = self.stream_url.write().await;
            *stream_url = Some(url.clone());
        }
        {
            let mut stream_title = self.stream_title.write().await;
            *stream_title = Some(title.clone());
        }

        let task = StreamTask {
            key: key.clone(),
            prewarm,
            generation,
            token: task_token,
        };
        let start_result = if mode.is_enabled() {
            self.start_transcoded(title, url, config, task).await
        } else {
            self.start_passthrough(
                url,
                config.prewarm_keepalive_secs,
                config.passthrough_chunk_bytes,
                config.passthrough_partial_flush_ms,
                task,
            )
            .await
        };

        if let Err(err) = start_result {
            self.clear_if_active(&key, generation).await;
            return Err(err);
        }

        Ok(generation)
    }

    async fn start_passthrough(
        &self,
        url: String,
        prewarm_keepalive_secs: u64,
        configured_chunk_bytes: usize,
        partial_flush_ms: u64,
        task: StreamTask,
    ) -> Result<(), ProxyError> {
        tracing::info!("Starting passthrough connection to channel at url: {}", url);
        let parsed_url = reqwest::Url::parse(&url).expect("failed to parse stream url");
        let request = reqwest::Request::new(reqwest::Method::GET, parsed_url);

        let response = self
            .client
            .execute(request)
            .await
            .map_err(|e| ProxyError::UpstreamRequest { source: e })?
            .error_for_status()
            .map_err(|e| ProxyError::UpstreamRequest { source: e })?;

        let stream = response.bytes_stream();
        let tx_clone = self.sender.clone();
        let upstream_clone = self.clone();
        let StreamTask {
            key,
            prewarm,
            generation,
            token: task_token,
        } = task;

        tokio::spawn(async move {
            tokio::pin!(stream);
            let prewarm_deadline = tokio::time::Instant::now()
                + tokio::time::Duration::from_secs(prewarm_keepalive_secs.max(1));
            let mut idle_checks = tokio::time::interval(PRODUCER_IDLE_GRACE);
            idle_checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let partial_flush_interval = Duration::from_millis(partial_flush_ms.max(1));
            let mut partial_flushes = tokio::time::interval_at(
                tokio::time::Instant::now() + partial_flush_interval,
                partial_flush_interval,
            );
            partial_flushes.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut chunker = PassthroughChunker::new(configured_chunk_bytes);
            let mut first_batch_pending = !prewarm;

            loop {
                tokio::select! {
                    biased;
                    _ = task_token.cancelled() => {
                        tracing::info!("Passthrough upstream cancelled (channel switch): {}", url);
                        break;
                    }
                    _ = idle_checks.tick() => {
                        let keepalive_elapsed = !prewarm || tokio::time::Instant::now() >= prewarm_deadline;
                        if keepalive_elapsed
                            && tx_clone.receiver_count() == 0
                            && upstream_clone
                                .retire_after_idle_grace(
                                    &key,
                                    generation,
                                    &task_token,
                                    &tx_clone,
                                    tokio::time::sleep(PRODUCER_IDLE_GRACE),
                                )
                                .await
                        {
                            tracing::debug!("No subscribers left for {}, closing passthrough stream", url);
                            break;
                        }
                    }
                    _ = partial_flushes.tick() => {
                        if !task_is_current(&upstream_clone.generation, generation, &task_token) {
                            break;
                        }

                        if let Some(bytes) = chunker.flush_partial()
                            && let Err(e) = tx_clone.send(StreamChunk { generation, bytes })
                        {
                            tracing::debug!(error = %e, "partial broadcast send failed (no receivers?)");
                        }
                    }
                    chunk = stream.next() => {
                        match chunk {
                            Some(Ok(bytes)) => {
                                if !task_is_current(&upstream_clone.generation, generation, &task_token) {
                                    break;
                                }

                                let mut chunks = chunker.push(&bytes);
                                if first_batch_pending && chunks.is_empty() {
                                    // Send the first complete packets before the periodic flush.
                                    chunks.extend(chunker.flush_partial());
                                }
                                if !chunks.is_empty() {
                                    first_batch_pending = false;
                                }

                                for bytes in chunks {
                                    if let Err(e) = tx_clone.send(StreamChunk { generation, bytes }) {
                                        tracing::debug!(error = %e, "broadcast send failed (no receivers?)");
                                    }
                                }
                            }
                            Some(Err(e)) => {
                                tracing::warn!(error = %e, "upstream passthrough stream error");
                                break;
                            }
                            None => {
                                // Mark this producer as committed to exit before awaiting the
                                // lifecycle lock, then atomically flush and clear if still current.
                                task_token.cancel();
                                upstream_clone
                                    .finish_passthrough_at_eof(
                                        &key,
                                        &mut chunker,
                                        generation,
                                        &tx_clone,
                                    )
                                    .await;
                                tracing::debug!("Upstream passthrough stream ended: {}", url);
                                break;
                            }
                        }
                    }
                }
            }

            task_token.cancel();
            upstream_clone.clear_task_if_active(&key, generation).await;
            tracing::debug!("Closing passthrough connection to url: {}", url);
        });

        Ok(())
    }

    async fn start_transcoded(
        &self,
        title: String,
        url: String,
        config: AppConfig,
        task: StreamTask,
    ) -> Result<(), ProxyError> {
        tracing::info!(
            channel = %title,
            audio_to_aac = config.transcode_full_hd_audio_to_aac,
            video_to_h264 = config.transcode_full_hd_video_to_h264,
            "Starting transcoded upstream connection"
        );

        let mode = transcode_mode_for_channel(&config, &title);
        let mut cmd = Command::new(&config.ffmpeg_path);
        cmd.arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-nostats")
            .arg("-fflags")
            .arg("+discardcorrupt")
            .arg("-err_detect")
            .arg("ignore_err")
            .arg("-analyzeduration")
            .arg("0")
            .arg("-probesize")
            .arg("64k")
            .arg("-i")
            .arg(&url)
            .arg("-map")
            .arg("0:v:0")
            .arg("-map")
            .arg("0:a:0?");

        if mode.video_to_h264 {
            cmd.arg("-c:v").arg(&config.ffmpeg_video_encoder);

            if config.ffmpeg_video_output_fps > 0 {
                cmd.arg("-r")
                    .arg(config.ffmpeg_video_output_fps.to_string());
            }

            if config.ffmpeg_video_threads > 0 {
                cmd.arg("-threads")
                    .arg(config.ffmpeg_video_threads.to_string());
            }

            cmd.arg("-bf")
                .arg("0")
                .arg("-maxrate")
                .arg(format!("{}k", config.ffmpeg_video_maxrate_kbps))
                .arg("-bufsize")
                .arg(format!("{}k", config.ffmpeg_video_bufsize_kbps));

            if config.ffmpeg_video_encoder == "libx264" {
                let gop = (config.ffmpeg_video_output_fps.max(25) * 2).to_string();
                cmd.arg("-preset")
                    .arg(&config.ffmpeg_video_preset)
                    .arg("-crf")
                    .arg(config.ffmpeg_video_crf.to_string())
                    .arg("-tune")
                    .arg("zerolatency")
                    .arg("-pix_fmt")
                    .arg("yuv420p")
                    .arg("-profile:v")
                    .arg("high")
                    .arg("-level:v")
                    .arg("4.0")
                    .arg("-g")
                    .arg(&gop)
                    .arg("-keyint_min")
                    .arg(gop)
                    .arg("-sc_threshold")
                    .arg("0");
            } else if config.ffmpeg_video_encoder == "h264_v4l2m2m" {
                cmd.arg("-pix_fmt").arg("yuv420p");
            }
        } else {
            cmd.arg("-c:v").arg("copy");
        }

        if mode.audio_to_aac {
            cmd.arg("-c:a")
                .arg("aac")
                .arg("-ac")
                .arg("2")
                .arg("-ar")
                .arg("48000")
                .arg("-b:a")
                .arg(format!("{}k", config.ffmpeg_audio_bitrate_kbps));
        } else {
            cmd.arg("-c:a").arg("copy");
        }

        let mut child = cmd
            .arg("-muxdelay")
            .arg("0")
            .arg("-muxpreload")
            .arg("0")
            .arg("-flush_packets")
            .arg("1")
            .arg("-f")
            .arg("mpegts")
            .arg("pipe:1")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| ProxyError::TranscoderStart { source: e })?;

        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| ProxyError::TranscoderStart {
                source: std::io::Error::other("ffmpeg stdout not piped"),
            })?;

        let tx_clone = self.sender.clone();
        let upstream_clone = self.clone();
        let read_chunk_bytes = config.transcoded_read_chunk_bytes.max(4096);
        let StreamTask {
            key,
            prewarm,
            generation,
            token: task_token,
        } = task;

        tokio::spawn(async move {
            let mut buffer = vec![0u8; read_chunk_bytes];
            let prewarm_deadline = tokio::time::Instant::now()
                + tokio::time::Duration::from_secs(config.prewarm_keepalive_secs.max(1));
            let mut idle_checks = tokio::time::interval(PRODUCER_IDLE_GRACE);
            idle_checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                tokio::select! {
                    biased;
                    _ = task_token.cancelled() => {
                        tracing::info!("Transcoded upstream cancelled (channel switch): {}", title);
                        break;
                    }
                    _ = idle_checks.tick() => {
                        let keepalive_elapsed = !prewarm || tokio::time::Instant::now() >= prewarm_deadline;
                        if keepalive_elapsed
                            && tx_clone.receiver_count() == 0
                            && upstream_clone
                                .retire_after_idle_grace(
                                    &key,
                                    generation,
                                    &task_token,
                                    &tx_clone,
                                    tokio::time::sleep(PRODUCER_IDLE_GRACE),
                                )
                                .await
                        {
                            tracing::debug!("No subscribers left for {}, stopping transcoder", title);
                            break;
                        }
                    }
                    read = stdout.read(&mut buffer) => {
                        match read {
                            Ok(0) => {
                                tracing::debug!("ffmpeg output ended for {}", title);
                                break;
                            }
                            Ok(read_bytes) => {
                                if !task_is_current(&upstream_clone.generation, generation, &task_token) {
                                    break;
                                }

                                let bytes = Bytes::copy_from_slice(&buffer[..read_bytes]);
                                if let Err(e) = tx_clone.send(StreamChunk { generation, bytes }) {
                                    tracing::debug!(error = %e, "broadcast send failed");
                                }
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "transcoded stream read error");
                                break;
                            }
                        }
                    }
                }
            }

            task_token.cancel();
            if let Err(e) = child.kill().await {
                tracing::debug!(error = %e, "failed to kill ffmpeg child");
            }
            let _ = child.wait().await;

            upstream_clone.clear_task_if_active(&key, generation).await;
            tracing::debug!("Closing transcoded connection to url: {}", url);
        });

        Ok(())
    }
}

fn downstream_stream(
    rx: broadcast::Receiver<StreamChunk>,
    minimum_generation: u64,
) -> impl tokio_stream::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
    async_stream::stream! {
        let mut rx_stream = tokio_stream::wrappers::BroadcastStream::new(rx);
        let mut accepted_generation = minimum_generation;

        while let Some(item) = rx_stream.next().await {
            match item {
                Ok(chunk) if chunk.generation >= accepted_generation => {
                    accepted_generation = chunk.generation;
                    yield Ok(chunk.bytes);
                }
                Ok(_) => {
                    // Ignore queued or delayed chunks from every superseded generation,
                    // including one superseded after this response was attached.
                }
                Err(error) => {
                    tracing::warn!(%error, "broadcast consumer lagged; terminating response");
                    yield Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("downstream stream lagged: {error}"),
                    ));
                    break;
                }
            }
        }
    }
}

pub async fn attach_to_stream(
    state: &AppState,
    title: &str,
    url: &str,
) -> Result<
    impl tokio_stream::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    ProxyError,
> {
    tracing::debug!("Attaching to stream at url {}", url);

    // Subscribe before starting the producer so its first chunk cannot observe zero
    // receivers. Generation filtering prevents queued previous-channel bytes leaking.
    let rx = state.upstream_manager.sender.subscribe();
    let abandoned = CancellationToken::new();
    let _abandon_on_drop = abandoned.clone().drop_guard();
    let manager = state.upstream_manager.clone();
    let (title, url, config) = (title.to_string(), url.to_string(), state.config.clone());

    // Runs on its own task: a client that hangs up drops this request, and the
    // start must still get to clean up after itself.
    let generation =
        tokio::spawn(async move { manager.run(title, url, false, config, abandoned).await })
            .await
            .map_err(|_| ProxyError::Superseded)??;

    Ok(downstream_stream(rx, generation))
}

/// Attach a browse preview. Unlike playback it ends when the channel changes.
pub async fn attach_to_preview(
    state: &AppState,
    title: &str,
    url: &str,
) -> Result<
    impl tokio_stream::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    ProxyError,
> {
    let abandoned = CancellationToken::new();
    let _abandon_on_drop = abandoned.clone().drop_guard();
    let manager = state.upstream_manager.clone();
    let sync_state = state.sync_state.clone();
    let (title, url, config) = (title.to_string(), url.to_string(), state.config.clone());

    let (rx, generation) = tokio::spawn(async move {
        manager
            .run_preview(title, url, config, &sync_state, abandoned)
            .await
    })
    .await
    .map_err(|_| ProxyError::Superseded)??;

    Ok(preview_stream(rx, generation))
}

fn preview_stream(
    mut rx: broadcast::Receiver<StreamChunk>,
    generation: u64,
) -> impl tokio_stream::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
    async_stream::stream! {
        // Falling behind also ends a preview: it is only worth watching live.
        while let Ok(chunk) = rx.recv().await {
            match chunk.generation.cmp(&generation) {
                std::cmp::Ordering::Less => continue,
                std::cmp::Ordering::Equal => yield Ok(chunk.bytes),
                std::cmp::Ordering::Greater => break,
            }
        }
    }
}

/*
 * Prewarm an upstream connection by starting the stream before any subscribers connect.
 * This reuses the UpstreamManager.run() method, so it benefits from the same
 * cancellation token mechanism and won't conflict with regular stream requests.
 */
pub async fn prewarm(state: &AppState, title: &str) -> Result<(), String> {
    let url = state
        .channels
        .get(title)
        .ok_or_else(|| format!("Channel not found: {}", title))?
        .url
        .clone();
    let mode = transcode_mode_for_channel(&state.config, title);

    if mode.is_enabled() && !state.config.prewarm_transcoded_streams {
        tracing::debug!(channel = %title, "prewarm skipped for transcoded stream");
        return Ok(());
    }

    // run() performs the active-task check under its lifecycle lock. Avoid a
    // separate key-only check here: idle retirement may already have committed.
    tracing::info!(channel = %title, upstream_url = %url, "prewarm ensuring upstream connection");
    state
        .upstream_manager
        .run(
            title.to_string(),
            url,
            true,
            state.config.clone(),
            CancellationToken::new(),
        )
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passthrough_chunker_normalizes_and_aligns_full_chunks() {
        let target = aligned_passthrough_chunk_bytes(32 * 1024);
        let input = vec![0x47; target * 2 + 17];
        let mut chunker = PassthroughChunker::new(32 * 1024);
        let mut output = Vec::new();

        for fragment in input.chunks(113) {
            output.extend(chunker.push(fragment));
        }
        output.extend(chunker.finish());

        assert_eq!(target, 32_712);
        assert_eq!(output.len(), 3);
        assert_eq!(output[0].len(), target);
        assert_eq!(output[1].len(), target);
        assert_eq!(output[2].len(), 17);
        assert_eq!(output[0].len() % MPEG_TS_PACKET_BYTES, 0);
        assert_eq!(output.concat(), input);
    }

    #[test]
    fn partial_flush_emits_complete_packets_and_retains_tail() {
        let packet_count = 3;
        let tail_bytes = 17;
        let input = vec![0x47; MPEG_TS_PACKET_BYTES * packet_count + tail_bytes];
        let mut chunker = PassthroughChunker::new(32 * 1024);

        assert!(chunker.push(&input).is_empty());
        let partial = chunker.flush_partial().unwrap();

        assert_eq!(partial.len(), MPEG_TS_PACKET_BYTES * packet_count);
        assert_eq!(partial.len() % MPEG_TS_PACKET_BYTES, 0);
        assert_eq!(chunker.flush_partial(), None);
        assert_eq!(chunker.finish().unwrap().len(), tail_bytes);
    }

    #[test]
    fn partial_flush_waits_until_one_complete_packet() {
        let mut chunker = PassthroughChunker::new(32 * 1024);

        assert!(chunker.push(&[0x47; MPEG_TS_PACKET_BYTES - 1]).is_empty());
        assert_eq!(chunker.flush_partial(), None);
        assert!(chunker.push(&[0x47]).is_empty());
        assert_eq!(chunker.flush_partial().unwrap().len(), MPEG_TS_PACKET_BYTES);
        assert_eq!(chunker.finish(), None);
    }

    #[test]
    fn passthrough_chunk_size_never_falls_below_one_ts_packet() {
        assert_eq!(aligned_passthrough_chunk_bytes(1), MPEG_TS_PACKET_BYTES);
        assert_eq!(
            aligned_passthrough_chunk_bytes(MPEG_TS_PACKET_BYTES + 1),
            MPEG_TS_PACKET_BYTES
        );
    }

    #[tokio::test]
    async fn downstream_lag_is_an_error_and_terminates_the_stream() {
        let sender = UpstreamManager::channel(2);
        let rx = sender.subscribe();
        for value in 0..3 {
            sender
                .send(StreamChunk {
                    generation: 1,
                    bytes: Bytes::from(vec![value]),
                })
                .unwrap();
        }

        let mut stream = Box::pin(downstream_stream(rx, 1));
        let error = stream.next().await.unwrap().unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("lagged"));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn downstream_generation_filter_is_monotonic() {
        let sender = UpstreamManager::channel(8);
        let rx = sender.subscribe();
        for (generation, bytes) in [
            (1, Bytes::from_static(b"initially stale")),
            (2, Bytes::from_static(b"current")),
            (3, Bytes::from_static(b"newer")),
            (2, Bytes::from_static(b"delayed old chunk")),
            (3, Bytes::from_static(b"latest")),
        ] {
            sender.send(StreamChunk { generation, bytes }).unwrap();
        }

        let mut stream = Box::pin(downstream_stream(rx, 2));
        for expected in [
            Bytes::from_static(b"current"),
            Bytes::from_static(b"newer"),
            Bytes::from_static(b"latest"),
        ] {
            assert_eq!(stream.next().await.unwrap().unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn idle_retirement_rechecks_receivers_before_committing() {
        let sender = UpstreamManager::channel(4);
        let manager = UpstreamManager::new(sender.clone());
        let token = CancellationToken::new();
        let generation = 1;
        let key = "stream-key";
        manager.generation.store(generation, Ordering::Release);
        *manager.stream_key.write().await = Some(key.to_string());
        *manager.cancel_token.write().await = token.clone();

        assert_eq!(sender.receiver_count(), 0);
        let (finish_grace, grace_finished) = tokio::sync::oneshot::channel::<()>();
        let retiring_manager = manager.clone();
        let retiring_sender = sender.clone();
        let retiring_token = token.clone();
        let retirement = tokio::spawn(async move {
            retiring_manager
                .retire_after_idle_grace(
                    key,
                    generation,
                    &retiring_token,
                    &retiring_sender,
                    async { grace_finished.await.unwrap() },
                )
                .await
        });

        // This models attach_to_stream subscribing before it waits in run().
        let receiver = sender.subscribe();
        finish_grace.send(()).unwrap();

        assert!(!retirement.await.unwrap());
        assert!(!token.is_cancelled());
        assert_eq!(manager.stream_key.read().await.as_deref(), Some(key));
        drop(receiver);
    }

    #[tokio::test]
    async fn idle_retirement_clears_active_state_before_a_later_attachment() {
        let sender = UpstreamManager::channel(4);
        let manager = UpstreamManager::new(sender.clone());
        let token = CancellationToken::new();
        let generation = 1;
        let key = "stream-key";
        manager.generation.store(generation, Ordering::Release);
        *manager.stream_key.write().await = Some(key.to_string());
        *manager.cancel_token.write().await = token.clone();

        let retired = manager
            .retire_after_idle_grace(key, generation, &token, &sender, std::future::ready(()))
            .await;

        assert!(retired);
        assert!(token.is_cancelled());
        assert!(manager.stream_key.read().await.is_none());

        let _later_receiver = sender.subscribe();
        assert!(manager.stream_key.read().await.is_none());
    }

    #[tokio::test]
    async fn residual_flush_is_fenced_by_a_concurrent_generation_transition() {
        let sender = UpstreamManager::channel(4);
        let mut receiver = sender.subscribe();
        let manager = UpstreamManager::new(sender.clone());
        let token = CancellationToken::new();
        let key = "stream-key";
        manager.generation.store(1, Ordering::Release);
        *manager.stream_key.write().await = Some(key.to_string());
        *manager.cancel_token.write().await = token.clone();

        let flushing_manager = manager.clone();
        let flushing_sender = sender.clone();
        let lifecycle_guard = manager.lock.lock().await;
        token.cancel();
        let flush = tokio::spawn(async move {
            let mut chunker = PassthroughChunker::new(MPEG_TS_PACKET_BYTES);
            assert!(chunker.push(b"residual").is_empty());
            flushing_manager
                .finish_passthrough_at_eof(key, &mut chunker, 1, &flushing_sender)
                .await
        });

        tokio::task::yield_now().await;
        manager.generation.store(2, Ordering::Release);
        drop(lifecycle_guard);

        assert!(!flush.await.unwrap());
        assert!(matches!(
            receiver.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn eof_commit_flushes_and_clears_before_releasing_lifecycle_lock() {
        let sender = UpstreamManager::channel(4);
        let mut receiver = sender.subscribe();
        let manager = UpstreamManager::new(sender.clone());
        let token = CancellationToken::new();
        let key = "stream-key";
        manager.generation.store(1, Ordering::Release);
        *manager.stream_key.write().await = Some(key.to_string());
        *manager.cancel_token.write().await = token.clone();
        let mut chunker = PassthroughChunker::new(MPEG_TS_PACKET_BYTES);
        assert!(chunker.push(b"residual").is_empty());

        token.cancel();
        assert!(
            manager
                .finish_passthrough_at_eof(key, &mut chunker, 1, &sender)
                .await
        );

        assert_eq!(receiver.try_recv().unwrap().bytes, b"residual"[..]);
        assert!(manager.stream_key.read().await.is_none());
    }

    #[test]
    fn current_task_guard_rejects_cancellation_and_generation_mismatch() {
        let current_generation = AtomicU64::new(2);
        let current_token = CancellationToken::new();
        assert!(task_is_current(&current_generation, 2, &current_token));

        current_token.cancel();
        assert!(!task_is_current(&current_generation, 2, &current_token));

        let old_token = CancellationToken::new();
        assert!(!task_is_current(&current_generation, 1, &old_token));
    }

    mod preview {
        use super::*;
        use tokio::io::AsyncWriteExt;

        /// A provider that streams forever, or accepts and never answers.
        async fn provider(answers: bool) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let mut request = [0u8; 1024];
                        let _ = socket.read(&mut request).await;
                        if !answers {
                            std::future::pending::<()>().await;
                        }
                        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
                        while socket.write_all(&[0x47; 1880]).await.is_ok() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    });
                }
            });
            url
        }

        fn config() -> AppConfig {
            config::Config::builder()
                .set_override("upstream_m3u_url", "")
                .unwrap()
                .build()
                .unwrap()
                .try_deserialize()
                .unwrap()
        }

        fn manager() -> UpstreamManager {
            UpstreamManager::new(UpstreamManager::channel(64))
        }

        async fn preview(
            manager: &UpstreamManager,
            url: &str,
            sync: &RwLock<SyncState>,
        ) -> Result<(broadcast::Receiver<StreamChunk>, u64), ProxyError> {
            manager
                .run_preview("p".into(), url.into(), config(), sync, CancellationToken::new())
                .await
        }

        async fn play(manager: &UpstreamManager, url: &str) -> Result<u64, ProxyError> {
            manager
                .run("c".into(), url.into(), false, config(), CancellationToken::new())
                .await
        }

        #[tokio::test]
        async fn refused_while_a_shared_channel_is_active() {
            let sync = RwLock::new(SyncState {
                active_channel_url: Some("x".into()),
                ..SyncState::default()
            });
            let result = preview(&manager(), &provider(true).await, &sync).await;
            assert!(matches!(result, Err(ProxyError::PreviewBusy)));
        }

        #[tokio::test]
        async fn never_replaces_playback_or_another_viewers_preview() {
            let manager = manager();
            let sync = RwLock::new(SyncState::default());
            let (a, b) = (provider(true).await, provider(true).await);

            let first = preview(&manager, &a, &sync).await.unwrap();
            assert!(matches!(preview(&manager, &b, &sync).await, Err(ProxyError::PreviewBusy)));
            // The same channel can be shared; once nobody watches it can be replaced.
            drop(preview(&manager, &a, &sync).await.unwrap());
            drop(first);
            drop(preview(&manager, &b, &sync).await.unwrap());

            play(&manager, &a).await.unwrap();
            assert!(!manager.is_previewing());
            assert!(matches!(preview(&manager, &b, &sync).await, Err(ProxyError::PreviewBusy)));
        }

        #[tokio::test]
        async fn ends_when_playback_takes_over() {
            let manager = manager();
            let sync = RwLock::new(SyncState::default());
            let (rx, generation) = preview(&manager, &provider(true).await, &sync).await.unwrap();
            let mut stream = Box::pin(preview_stream(rx, generation));
            assert!(stream.next().await.is_some());

            play(&manager, &provider(true).await).await.unwrap();
            let ended = async { while stream.next().await.is_some() {} };
            tokio::time::timeout(Duration::from_secs(2), ended).await.unwrap();
        }

        #[tokio::test]
        async fn a_connecting_preview_never_delays_playback() {
            let manager = manager();
            let dead = provider(false).await;
            let background = manager.clone();
            let connecting = tokio::spawn(async move {
                preview(&background, &dead, &RwLock::new(SyncState::default())).await
            });
            tokio::time::sleep(Duration::from_millis(100)).await;

            let live = provider(true).await;
            tokio::time::timeout(Duration::from_secs(1), play(&manager, &live))
                .await
                .expect("playback waited for the preview")
                .unwrap();
            assert!(matches!(connecting.await.unwrap(), Err(ProxyError::Superseded)));
        }

        #[tokio::test]
        async fn abandoning_a_join_leaves_the_stream_to_its_viewers() {
            let manager = manager();
            let url = provider(true).await;
            let _viewer = manager.sender.subscribe();
            play(&manager, &url).await.unwrap();

            let abandoned = CancellationToken::new();
            abandoned.cancel();
            let result = manager
                .start_unless("c".into(), url, false, config(), abandoned.cancelled())
                .await;
            assert!(matches!(result, Err(ProxyError::Superseded)));
            assert!(!manager.cancel_token.read().await.is_cancelled());
            assert!(manager.stream_key.read().await.is_some());
        }

        #[tokio::test]
        async fn an_abandoned_start_leaves_nothing_active() {
            let manager = manager();
            let dead = provider(false).await;
            let abandoned = CancellationToken::new();
            let (background, token) = (manager.clone(), abandoned.clone());
            let starting = tokio::spawn(async move {
                background.run("c".into(), dead, false, config(), token).await
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(manager.stream_key.read().await.is_some());

            abandoned.cancel();
            assert!(matches!(starting.await.unwrap(), Err(ProxyError::Superseded)));
            assert!(manager.stream_key.read().await.is_none());
        }
    }
}
