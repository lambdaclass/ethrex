#![forbid(unsafe_code)]

//! Unix domain socket NDJSON server for **Ethrex Streams** (Stage 1).
//!
//! Protocol v1 (newline-delimited JSON over a local `0600` Unix domain socket):
//! 1. Client connects and sends a single handshake line (`<= 16 KiB`, `5 s` timeout):
//!    `{"type":"subscribe","fromBlock":null,"includeReceipts":true,"includeLogs":true,"includeStateDiffs":true}`
//! 2. Server replies with either `{"type":"subscribed",...}` or `{"type":"error",...}` (and closes
//!    on error).
//! 3. Server streams zero or more replayed events followed seamlessly by live events (`seq` strictly
//!    monotonic, zero gap, zero duplicate across the replay-to-live boundary):
//!    - `{"type":"chain_committed","seq":...,"blocks":[...]}`
//!    - `{"type":"chain_reorged","seq":...,"commonAncestorNumber":...,"commonAncestorHash":...,"reverted":[...],"committed":[...]}`
//! 4. If a subscriber falls behind its bounded event or byte queue, or if continuity is invalidated
//!    fail-closed (e.g. external sync jump or oversized event), the server drops queued events,
//!    writes a final `{"type":"lagged",...}` line, and closes the connection.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[cfg(unix)]
use std::fmt;
#[cfg(unix)]
use std::sync::atomic::Ordering;

use ethrex_blockchain::streams::StreamHub;
#[cfg(unix)]
use ethrex_blockchain::streams::{StreamBlockData, StreamEvent, StreamSubscribeError};
#[cfg(unix)]
use ethrex_common::types::AccountUpdate;
use ethrex_storage::Store;
#[cfg(unix)]
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
#[cfg(unix)]
use tokio::sync::Semaphore;
#[cfg(unix)]
use tracing::{debug, info, warn};

/// Wire protocol version emitted in the `subscribed` ack.
pub const STREAM_PROTOCOL_VERSION: u32 = 1;
/// Hard cap on the client's initial NDJSON handshake line (`16 KiB`).
pub const MAX_HANDSHAKE_LINE_BYTES: usize = 16 * 1024;
/// Default deadline for completing the initial handshake line.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Default deadline for streaming, writing, and flushing a single NDJSON line.
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Default timeout for probing whether an existing socket file has a live listener.
#[cfg(unix)]
const STALE_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
/// Fixed ceiling on the reusable per-connection JSON streaming chunk buffer (`64 KiB`).
#[cfg(unix)]
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
/// Hard incremental ceiling on any single serialized NDJSON wire event frame (`64 MiB`).
#[cfg(unix)]
const MAX_WIRE_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
/// Cooperative yield cadence while streaming large blocks/logs/storage diffs on the async runtime.
#[cfg(unix)]
const YIELD_EVERY_ITEMS: usize = 256;
/// Conservative Unix domain socket `sun_path` length limit (104 bytes on BSD/macOS, 108 on Linux).
#[cfg(unix)]
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 104;

/// Configuration for the Ethrex Streams Unix domain socket server.
#[derive(Debug, Clone)]
pub struct StreamServerConfig {
    pub handshake_timeout: Duration,
    pub write_timeout: Duration,
    /// Hard cap on total simultaneous accepted connections (including pending handshakes and
    /// closing/lagged sockets) enforced BEFORE spawning a task.
    pub max_connections: usize,
}

impl Default for StreamServerConfig {
    fn default() -> Self {
        Self {
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            max_connections: 128,
        }
    }
}

/// Error returned when binding the Ethrex Streams Unix domain socket fails.
#[derive(Debug)]
pub struct StreamBindError {
    pub path: PathBuf,
    pub source: io::Error,
}

impl std::fmt::Display for StreamBindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "failed to bind Ethrex Streams socket at {}: {}",
            self.path.display(),
            self.source
        )
    }
}

impl std::error::Error for StreamBindError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[cfg(unix)]
fn default_true() -> bool {
    true
}

#[cfg(unix)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StreamSubscribeRequest {
    #[serde(rename = "type")]
    msg_type: String,
    #[serde(default)]
    from_block: Option<u64>,
    #[serde(default = "default_true")]
    include_receipts: bool,
    #[serde(default = "default_true")]
    include_logs: bool,
    #[serde(default = "default_true")]
    include_state_diffs: bool,
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
struct StreamFilter {
    include_receipts: bool,
    include_logs: bool,
    include_state_diffs: bool,
}

#[cfg(unix)]
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum StreamControlMessage {
    #[serde(rename_all = "camelCase")]
    Subscribed {
        version: u32,
        chain_id: u64,
        subscriber_id: u64,
        head_block_number: Option<u64>,
        buffer_blocks: usize,
        replayed_events: usize,
    },
    #[serde(rename_all = "camelCase")]
    Lagged {
        reason: &'static str,
        head_block_number: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Error {
        code: &'static str,
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        earliest_buffered_block: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        head_block_number: Option<u64>,
    },
}

#[cfg(unix)]
struct StackBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

#[cfg(unix)]
impl<const N: usize> StackBuf<N> {
    fn new() -> Self {
        Self {
            buf: [0u8; N],
            len: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

#[cfg(unix)]
impl<const N: usize> fmt::Write for StackBuf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let bytes = s.as_bytes();
        let end = self.len.checked_add(bytes.len()).ok_or(fmt::Error)?;
        if end > N {
            return Err(fmt::Error);
        }
        self.buf[self.len..end].copy_from_slice(bytes);
        self.len = end;
        Ok(())
    }
}

#[cfg(unix)]
fn fmt_hex_lower_quoted(val: impl fmt::LowerHex) -> io::Result<StackBuf<96>> {
    use fmt::Write as _;
    let mut tmp = StackBuf::<96>::new();
    write!(&mut tmp, "\"{val:#x}\"")
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "hex format overflow"))?;
    Ok(tmp)
}

#[cfg(unix)]
fn fmt_u64(val: u64) -> io::Result<StackBuf<32>> {
    use fmt::Write as _;
    let mut tmp = StackBuf::<32>::new();
    write!(&mut tmp, "{val}")
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "u64 format overflow"))?;
    Ok(tmp)
}

#[cfg(unix)]
fn fmt_usize(val: usize) -> io::Result<StackBuf<32>> {
    use fmt::Write as _;
    let mut tmp = StackBuf::<32>::new();
    write!(&mut tmp, "{val}")
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "usize format overflow"))?;
    Ok(tmp)
}

/// Chunked async NDJSON writer with strict O(1) memory per connection (`<= 64 KiB` reusable
/// buffer), incremental `max_bytes` enforcement, zero intermediate heap allocations, and
/// cooperative runtime yielding — eliminating shared encoder/frame semaphores, cross-subscriber
/// starvation, and `spawn_blocking` tasks by construction.
#[cfg(unix)]
struct AsyncBoundedJsonWriter<'a, W> {
    writer: &'a mut W,
    buf: &'a mut Vec<u8>,
    total_written: usize,
    max_bytes: usize,
    items_since_yield: usize,
}

#[cfg(unix)]
impl<'a, W: AsyncWrite + Unpin> AsyncBoundedJsonWriter<'a, W> {
    fn new(writer: &'a mut W, buf: &'a mut Vec<u8>, max_bytes: usize) -> Self {
        buf.clear();
        Self {
            writer,
            buf,
            total_written: 0,
            max_bytes,
            items_since_yield: 0,
        }
    }

    fn frame_too_large(&self) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "serialized stream frame exceeded max size ({} bytes)",
                self.max_bytes
            ),
        )
    }

    fn charge_bytes(&mut self, additional: usize) -> io::Result<()> {
        let next_total = self
            .total_written
            .checked_add(additional)
            .ok_or_else(|| self.frame_too_large())?;
        if next_total > self.max_bytes {
            return Err(self.frame_too_large());
        }
        self.total_written = next_total;
        Ok(())
    }

    fn ensure_buf_cap(&mut self, needed: usize) {
        debug_assert!(needed <= STREAM_CHUNK_BYTES);
        if self.buf.capacity() < needed {
            let target = needed.next_power_of_two().min(STREAM_CHUNK_BYTES);
            self.buf.reserve_exact(target - self.buf.len());
        }
    }

    async fn bump_yield(&mut self, weight: usize) {
        self.items_since_yield = self.items_since_yield.saturating_add(weight);
        if self.items_since_yield >= YIELD_EVERY_ITEMS {
            self.items_since_yield = 0;
            tokio::task::yield_now().await;
        }
    }

    async fn flush_buf(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            self.writer.write_all(self.buf).await?;
            self.buf.clear();
            self.bump_yield(16).await;
        }
        Ok(())
    }

    async fn write_raw(&mut self, mut data: &[u8]) -> io::Result<()> {
        self.charge_bytes(data.len())?;
        while !data.is_empty() {
            if self.buf.len() >= STREAM_CHUNK_BYTES {
                self.flush_buf().await?;
            }
            let avail = STREAM_CHUNK_BYTES - self.buf.len();
            if self.buf.is_empty() && data.len() >= STREAM_CHUNK_BYTES {
                let (head, rest) = data.split_at(STREAM_CHUNK_BYTES);
                self.writer.write_all(head).await?;
                data = rest;
                self.bump_yield(16).await;
            } else {
                let take = data.len().min(avail);
                self.ensure_buf_cap(self.buf.len() + take);
                self.buf.extend_from_slice(&data[..take]);
                data = &data[take..];
            }
        }
        Ok(())
    }

    async fn write_hex_lower_str(&mut self, val: impl fmt::LowerHex) -> io::Result<()> {
        let tmp = fmt_hex_lower_quoted(val)?;
        self.write_raw(tmp.as_bytes()).await
    }

    async fn write_u64(&mut self, val: u64) -> io::Result<()> {
        let tmp = fmt_u64(val)?;
        self.write_raw(tmp.as_bytes()).await
    }

    async fn write_usize(&mut self, val: usize) -> io::Result<()> {
        let tmp = fmt_usize(val)?;
        self.write_raw(tmp.as_bytes()).await
    }

    async fn write_bool(&mut self, val: bool) -> io::Result<()> {
        self.write_raw(if val { b"true" } else { b"false" }).await
    }

    async fn write_hex_bytes_str(&mut self, bytes: &[u8]) -> io::Result<()> {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        // Pre-check total encoded hex + quotes length so an oversized log/bytecode fails in O(1)
        // before flushing megabytes onto the wire.
        let total_hex_plus_quotes = bytes
            .len()
            .checked_mul(2)
            .and_then(|n| n.checked_add(4))
            .ok_or_else(|| self.frame_too_large())?;
        if self
            .total_written
            .checked_add(total_hex_plus_quotes)
            .is_none_or(|t| t > self.max_bytes)
        {
            return Err(self.frame_too_large());
        }

        self.write_raw(b"\"0x").await?;
        let mut offset = 0usize;
        while offset < bytes.len() {
            if self.buf.len() + 2 > STREAM_CHUNK_BYTES {
                self.flush_buf().await?;
            }
            let avail_raw = (STREAM_CHUNK_BYTES - self.buf.len()) / 2;
            let take = (bytes.len() - offset).min(avail_raw);
            let hex_len = take.checked_mul(2).ok_or_else(|| self.frame_too_large())?;
            self.charge_bytes(hex_len)?;
            self.ensure_buf_cap(self.buf.len() + hex_len);
            for &b in &bytes[offset..offset + take] {
                self.buf.push(HEX[(b >> 4) as usize]);
                self.buf.push(HEX[(b & 0x0f) as usize]);
            }
            offset += take;
            if self.buf.len() >= STREAM_CHUNK_BYTES {
                self.flush_buf().await?;
            }
        }
        self.write_raw(b"\"").await
    }

    async fn finish(mut self) -> io::Result<()> {
        self.write_raw(b"\n").await?;
        self.flush_buf().await?;
        self.writer.flush().await
    }
}

#[cfg(unix)]
async fn write_account_update<W: AsyncWrite + Unpin>(
    w: &mut AsyncBoundedJsonWriter<'_, W>,
    upd: &AccountUpdate,
) -> io::Result<()> {
    w.write_raw(b"{\"address\":").await?;
    w.write_hex_lower_str(upd.address).await?;
    w.write_raw(b",\"removed\":").await?;
    w.write_bool(upd.removed).await?;
    w.write_raw(b",\"removedStorage\":").await?;
    w.write_bool(upd.removed_storage).await?;
    if let Some(info) = &upd.info {
        w.write_raw(b",\"nonce\":").await?;
        w.write_u64(info.nonce).await?;
        w.write_raw(b",\"balance\":").await?;
        w.write_hex_lower_str(info.balance).await?;
        w.write_raw(b",\"codeHash\":").await?;
        w.write_hex_lower_str(info.code_hash).await?;
    }
    if let Some(code) = &upd.code {
        w.write_raw(b",\"code\":").await?;
        w.write_hex_bytes_str(code.code()).await?;
    }
    w.write_raw(b",\"storage\":{").await?;
    for (i, (slot, val)) in upd.added_storage.iter().enumerate() {
        if i > 0 {
            w.write_raw(b",").await?;
        }
        w.write_hex_lower_str(slot).await?;
        w.write_raw(b":").await?;
        w.write_hex_lower_str(val).await?;
        w.bump_yield(1).await;
    }
    w.write_raw(b"}}").await
}

#[cfg(unix)]
async fn write_stream_block<W: AsyncWrite + Unpin>(
    w: &mut AsyncBoundedJsonWriter<'_, W>,
    d: &StreamBlockData,
    filter: StreamFilter,
) -> io::Result<()> {
    w.write_raw(b"{\"number\":").await?;
    w.write_u64(d.number).await?;
    w.write_raw(b",\"hash\":").await?;
    w.write_hex_lower_str(d.hash).await?;
    w.write_raw(b",\"parentHash\":").await?;
    w.write_hex_lower_str(d.parent_hash).await?;
    w.write_raw(b",\"stateRoot\":").await?;
    w.write_hex_lower_str(d.state_root).await?;
    w.write_raw(b",\"receiptsRoot\":").await?;
    w.write_hex_lower_str(d.receipts_root).await?;
    w.write_raw(b",\"timestamp\":").await?;
    w.write_u64(d.timestamp).await?;
    w.write_raw(b",\"gasLimit\":").await?;
    w.write_u64(d.gas_limit).await?;
    w.write_raw(b",\"gasUsed\":").await?;
    w.write_u64(d.gas_used).await?;
    if let Some(bf) = d.base_fee_per_gas {
        w.write_raw(b",\"baseFeePerGas\":").await?;
        w.write_u64(bf).await?;
    }
    w.write_raw(b",\"coinbase\":").await?;
    w.write_hex_lower_str(d.coinbase).await?;
    w.write_raw(b",\"transactionCount\":").await?;
    w.write_usize(d.transaction_hashes.len()).await?;
    w.write_raw(b",\"transactionHashes\":[").await?;
    for (i, h) in d.transaction_hashes.iter().enumerate() {
        if i > 0 {
            w.write_raw(b",").await?;
        }
        w.write_hex_lower_str(h).await?;
        w.bump_yield(1).await;
    }
    w.write_raw(b"]").await?;

    if d.receipts.len() != d.transaction_hashes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "stream block {} receipt count ({}) does not match transaction count ({})",
                d.number,
                d.receipts.len(),
                d.transaction_hashes.len()
            ),
        ));
    }

    if filter.include_receipts {
        w.write_raw(b",\"receipts\":[").await?;
        for (idx, r) in d.receipts.iter().enumerate() {
            if idx > 0 {
                w.write_raw(b",").await?;
            }
            w.write_raw(b"{\"txIndex\":").await?;
            w.write_usize(idx).await?;
            w.write_raw(b",\"txHash\":").await?;
            w.write_hex_lower_str(&d.transaction_hashes[idx]).await?;
            w.write_raw(b",\"succeeded\":").await?;
            w.write_bool(r.succeeded).await?;
            w.write_raw(b",\"cumulativeGasUsed\":").await?;
            w.write_u64(r.cumulative_gas_used).await?;
            w.write_raw(b",\"logCount\":").await?;
            w.write_usize(r.logs.len()).await?;
            w.write_raw(b"}").await?;
            w.bump_yield(1).await;
        }
        w.write_raw(b"]").await?;
    }

    if filter.include_logs {
        w.write_raw(b",\"logs\":[").await?;
        let mut global_log_index = 0usize;
        let mut first_log = true;
        for (tx_idx, receipt) in d.receipts.iter().enumerate() {
            let tx_hash = &d.transaction_hashes[tx_idx];
            for log in &receipt.logs {
                if !first_log {
                    w.write_raw(b",").await?;
                }
                first_log = false;
                w.write_raw(b"{\"txIndex\":").await?;
                w.write_usize(tx_idx).await?;
                w.write_raw(b",\"txHash\":").await?;
                w.write_hex_lower_str(tx_hash).await?;
                w.write_raw(b",\"logIndex\":").await?;
                w.write_usize(global_log_index).await?;
                w.write_raw(b",\"address\":").await?;
                w.write_hex_lower_str(log.address).await?;
                w.write_raw(b",\"topics\":[").await?;
                for (ti, topic) in log.topics.iter().enumerate() {
                    if ti > 0 {
                        w.write_raw(b",").await?;
                    }
                    w.write_hex_lower_str(topic).await?;
                }
                w.write_raw(b"],\"data\":").await?;
                w.write_hex_bytes_str(log.data.as_ref()).await?;
                w.write_raw(b"}").await?;
                global_log_index = global_log_index.saturating_add(1);
                w.bump_yield(1).await;
            }
        }
        w.write_raw(b"]").await?;
    }

    if filter.include_state_diffs {
        match &d.account_updates {
            Some(updates) => {
                w.write_raw(b",\"stateDiffs\":[").await?;
                for (i, upd) in updates.iter().enumerate() {
                    if i > 0 {
                        w.write_raw(b",").await?;
                    }
                    write_account_update(w, upd).await?;
                    w.bump_yield(1).await;
                }
                w.write_raw(b"]").await?;
            }
            None => {
                w.write_raw(b",\"stateDiffs\":null").await?;
            }
        }
    }

    w.write_raw(b"}").await
}

#[cfg(unix)]
async fn write_stream_event_with_limit<W: AsyncWrite + Unpin>(
    writer: &mut W,
    buf: &mut Vec<u8>,
    event: &StreamEvent,
    filter: StreamFilter,
    max_bytes: usize,
) -> io::Result<()> {
    let mut w = AsyncBoundedJsonWriter::new(writer, buf, max_bytes);
    match event {
        StreamEvent::ChainCommitted { seq, blocks } => {
            w.write_raw(b"{\"type\":\"chain_committed\",\"seq\":")
                .await?;
            w.write_u64(*seq).await?;
            w.write_raw(b",\"blocks\":[").await?;
            for (i, b) in blocks.iter().enumerate() {
                if i > 0 {
                    w.write_raw(b",").await?;
                }
                write_stream_block(&mut w, b, filter).await?;
            }
            w.write_raw(b"]}").await?;
        }
        StreamEvent::ChainReorged {
            seq,
            common_ancestor_number,
            common_ancestor_hash,
            reverted,
            committed,
        } => {
            w.write_raw(b"{\"type\":\"chain_reorged\",\"seq\":").await?;
            w.write_u64(*seq).await?;
            w.write_raw(b",\"commonAncestorNumber\":").await?;
            w.write_u64(*common_ancestor_number).await?;
            w.write_raw(b",\"commonAncestorHash\":").await?;
            w.write_hex_lower_str(common_ancestor_hash).await?;
            w.write_raw(b",\"reverted\":[").await?;
            for (i, b) in reverted.iter().enumerate() {
                if i > 0 {
                    w.write_raw(b",").await?;
                }
                write_stream_block(&mut w, b, filter).await?;
            }
            w.write_raw(b"],\"committed\":[").await?;
            for (i, b) in committed.iter().enumerate() {
                if i > 0 {
                    w.write_raw(b",").await?;
                }
                write_stream_block(&mut w, b, filter).await?;
            }
            w.write_raw(b"]}").await?;
        }
    }
    w.finish().await
}

/// Derives the sibling lockfile path (`.<name>.lock`) used by [`StreamListener::bind`] to
/// serialize concurrent startups on fresh or stale Unix socket paths.
///
/// Exposed publicly so startup preflight and `ethrex doctor` can reject collisions with both the
/// socket path and its sibling lockfile before destructive storage operations.
pub fn stream_socket_lock_path(socket_path: &Path) -> Option<PathBuf> {
    let file_name = socket_path.file_name()?;
    let parent = match socket_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let mut lock_name = std::ffi::OsString::from(".");
    lock_name.push(file_name);
    lock_name.push(".lock");
    Some(parent.join(lock_name))
}

/// Pre-bound, `0600`-hardened Unix domain socket listener with exclusive sibling lockfile and
/// RAII `(dev, ino)`-verified cleanup.
///
/// Field declaration order is load-bearing: `Drop::drop` removes the owned socket inode BEFORE
/// `_lock_file` is dropped and its OS kernel flock is released.
///
/// Can be bound during node preflight (before destructive storage preparation) and later turned
/// into a [`BoundStreamServer`] via [`BoundStreamServer::from_listener`].
#[cfg(unix)]
pub struct StreamListener {
    listener: UnixListener,
    path: PathBuf,
    dev: u64,
    ino: u64,
    cleaned_up: bool,
    _lock_file: std::fs::File,
}

#[cfg(unix)]
impl StreamListener {
    /// Atomically bind a `0600` Unix domain socket at `path` with zero umask exposure window:
    /// 1. Acquires a non-blocking exclusive OS kernel lock (`File::try_lock`) on sibling
    ///    `.<name>.lock` (held for the entire lifetime of `StreamListener`) so concurrent startups
    ///    targeting the same fresh or stale socket path strictly serialize with exactly one winner.
    /// 2. Binds inside a private `0700` sibling staging directory on the same filesystem.
    /// 3. Applies `chmod 0600` to the socket BEFORE exposing it at `path`.
    /// 4. Refuses symlinks, non-socket files, and live listening sockets (bounded 500 ms probe).
    /// 5. Uses `hard_link` for fresh paths (fails closed if raced) or `rename` for verified stale
    ///    sockets under the exclusive lock, and RAII-cleans staging artifacts on every error path.
    pub async fn bind(path: &Path) -> Result<Self, StreamBindError> {
        use std::os::unix::fs::{
            DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
        };
        use std::sync::atomic::AtomicU64;

        static BIND_NONCE: AtomicU64 = AtomicU64::new(1);

        let fail = |source: io::Error| StreamBindError {
            path: path.to_path_buf(),
            source,
        };

        // Validate final pathname length against conservative Unix `sun_path` limit before staging.
        if path.as_os_str().as_encoded_bytes().len() >= MAX_UNIX_SOCKET_PATH_BYTES {
            return Err(fail(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Unix domain socket path exceeds {MAX_UNIX_SOCKET_PATH_BYTES}-byte sun_path limit: {}",
                    path.display()
                ),
            )));
        }

        let lock_path = stream_socket_lock_path(path).ok_or_else(|| {
            fail(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Unix domain socket path must include a file name: {}",
                    path.display()
                ),
            ))
        })?;

        // Fail closed immediately on non-socket / symlink targets before creating a lockfile.
        if let Ok(meta) = std::fs::symlink_metadata(path)
            && !meta.file_type().is_socket()
        {
            return Err(fail(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("refusing to replace non-socket path at {}", path.display()),
            )));
        }

        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        if !parent.exists() {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(parent).map_err(fail)?;
        }

        // Acquire a non-blocking exclusive OS kernel lock on `.<name>.lock` (never unlinked,
        // avoiding flock-unlink inode races, and automatically released by the kernel on crash).
        // This guarantees strictly one winner when concurrent startups race on a stale socket.
        if let Ok(meta) = std::fs::symlink_metadata(&lock_path)
            && !meta.file_type().is_file()
        {
            return Err(fail(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "refusing to use non-regular stream lockfile at {}",
                    lock_path.display()
                ),
            )));
        }
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .map_err(fail)?;
        let opened_meta = lock_file.metadata().map_err(fail)?;
        let path_meta = std::fs::symlink_metadata(&lock_path).map_err(fail)?;
        if !opened_meta.file_type().is_file()
            || !path_meta.file_type().is_file()
            || opened_meta.dev() != path_meta.dev()
            || opened_meta.ino() != path_meta.ino()
        {
            return Err(fail(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "stream lockfile path {} changed or is not a regular file",
                    lock_path.display()
                ),
            )));
        }
        match lock_file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(fail(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!(
                        "another Ethrex Streams listener is already binding or active on {}",
                        path.display()
                    ),
                )));
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(fail(err)),
        }
        // Enforce `0600` on the open fd (`fchmod`) even when reusing a pre-existing lockfile.
        lock_file
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(fail)?;

        // Reject symlinks / non-socket targets under the exclusive lock before staging anything.
        let existing_stale_id: Option<(u64, u64)> = match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if !meta.file_type().is_socket() {
                    return Err(fail(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("refusing to replace non-socket path at {}", path.display()),
                    )));
                }
                // Bounded non-blocking liveness probe.
                match tokio::time::timeout(STALE_PROBE_TIMEOUT, UnixStream::connect(path)).await {
                    Ok(Ok(_live_stream)) => {
                        return Err(fail(io::Error::new(
                            io::ErrorKind::AddrInUse,
                            format!("another listener is already active on {}", path.display()),
                        )));
                    }
                    Ok(Err(err))
                        if matches!(
                            err.kind(),
                            io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                        ) =>
                    {
                        Some((meta.dev(), meta.ino()))
                    }
                    Ok(Err(err)) => {
                        return Err(fail(io::Error::new(
                            err.kind(),
                            format!(
                                "refusing to replace existing socket at {}: {err}",
                                path.display()
                            ),
                        )));
                    }
                    Err(_elapsed) => {
                        return Err(fail(io::Error::new(
                            io::ErrorKind::AddrInUse,
                            format!(
                                "timed out probing existing socket at {}; refusing to replace",
                                path.display()
                            ),
                        )));
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(fail(err)),
        };

        // Private `0700` staging directory on the same filesystem so the socket is `0600` BEFORE
        // it ever becomes visible at `path`.
        let pid = std::process::id();
        let nonce = BIND_NONCE.fetch_add(1, Ordering::Relaxed);
        let staging_dir = parent.join(format!(".ethrex-stream-bind-{pid}-{nonce}"));
        let staging_sock = staging_dir.join("s");

        struct StagingGuard {
            sock: PathBuf,
            dir: PathBuf,
        }
        impl Drop for StagingGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.sock);
                let _ = std::fs::remove_dir(&self.dir);
            }
        }

        let mut dir_builder = std::fs::DirBuilder::new();
        dir_builder.mode(0o700);
        dir_builder.create(&staging_dir).map_err(fail)?;
        let _staging_guard = StagingGuard {
            sock: staging_sock.clone(),
            dir: staging_dir,
        };

        let listener = UnixListener::bind(&staging_sock).map_err(fail)?;
        std::fs::set_permissions(&staging_sock, std::fs::Permissions::from_mode(0o600))
            .map_err(fail)?;
        let bound_meta = std::fs::symlink_metadata(&staging_sock).map_err(fail)?;

        if let Some((stale_dev, stale_ino)) = existing_stale_id {
            // Re-verify the target is still the exact stale socket inode before atomic rename.
            match std::fs::symlink_metadata(path) {
                Ok(cur)
                    if cur.file_type().is_socket()
                        && cur.dev() == stale_dev
                        && cur.ino() == stale_ino =>
                {
                    std::fs::rename(&staging_sock, path).map_err(fail)?;
                }
                Ok(_) => {
                    return Err(fail(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "socket path {} changed concurrently during bind; aborting",
                            path.display()
                        ),
                    )));
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    std::fs::hard_link(&staging_sock, path).map_err(fail)?;
                }
                Err(err) => return Err(fail(err)),
            }
        } else {
            // Fresh path: `hard_link` fails atomically with `AlreadyExists` if raced.
            std::fs::hard_link(&staging_sock, path).map_err(fail)?;
        }

        Ok(Self {
            listener,
            path: path.to_path_buf(),
            dev: bound_meta.dev(),
            ino: bound_meta.ino(),
            cleaned_up: false,
            _lock_file: lock_file,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn remove_owned_socket(&mut self) {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        let Ok(meta) = std::fs::symlink_metadata(&self.path) else {
            return;
        };
        if !meta.file_type().is_socket() || meta.dev() != self.dev || meta.ino() != self.ino {
            return;
        }
        if let Err(err) = std::fs::remove_file(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            warn!(
                path = %self.path.display(),
                error = %err,
                "Failed to remove Ethrex Streams Unix socket on shutdown"
            );
        }
    }
}

#[cfg(unix)]
impl Drop for StreamListener {
    fn drop(&mut self) {
        self.remove_owned_socket();
    }
}

/// Bound Unix domain socket server ready to run its ordered dispatcher and accept subscribers.
#[cfg(unix)]
pub struct BoundStreamServer {
    listener: StreamListener,
    chain_id: u64,
    store: Store,
    hub: Arc<StreamHub>,
    cancel: CancellationToken,
    config: StreamServerConfig,
}

#[cfg(unix)]
impl BoundStreamServer {
    pub fn from_listener(
        listener: StreamListener,
        chain_id: u64,
        store: Store,
        hub: Arc<StreamHub>,
        cancel: CancellationToken,
    ) -> Self {
        let max_connections = hub.config().max_subscribers.saturating_add(16).min(1024);
        Self::from_listener_with_config(
            listener,
            chain_id,
            store,
            hub,
            cancel,
            StreamServerConfig {
                max_connections,
                ..StreamServerConfig::default()
            },
        )
    }

    pub fn from_listener_with_config(
        listener: StreamListener,
        chain_id: u64,
        store: Store,
        hub: Arc<StreamHub>,
        cancel: CancellationToken,
        config: StreamServerConfig,
    ) -> Self {
        Self {
            listener,
            chain_id,
            store,
            hub,
            cancel,
            config,
        }
    }

    pub fn socket_path(&self) -> &Path {
        self.listener.path()
    }

    /// Run the ordered [`StreamHub`] ingestion dispatcher and accept-loop until `cancel` fires,
    /// then clean up the owned socket inode.
    pub async fn serve(mut self) -> io::Result<()> {
        info!(
            socket = %self.listener.path().display(),
            buffer_blocks = self.hub.config().buffer_blocks,
            max_subscribers = self.hub.config().max_subscribers,
            max_connections = self.config.max_connections,
            "Ethrex Streams Unix domain socket server listening"
        );

        // Spawn the single ordered ingestion dispatcher that drains FCU commit-boundary events
        // off the FCU thread.
        let dispatcher_handle = tokio::spawn(
            Arc::clone(&self.hub).run_dispatcher(self.store.clone(), self.cancel.clone()),
        );

        let conn_semaphore = Arc::new(Semaphore::new(self.config.max_connections.max(1)));
        let mut active_tasks = tokio::task::JoinSet::new();

        loop {
            tokio::select! {
                _ = self.cancel.cancelled() => {
                    break;
                }
                accept_res = self.listener.listener.accept() => {
                    match accept_res {
                        Ok((stream, _addr)) => {
                            let Ok(permit) = Arc::clone(&conn_semaphore).try_acquire_owned() else {
                                debug!(
                                    max_connections = self.config.max_connections,
                                    "Ethrex Streams connection limit reached; dropping connection before spawn"
                                );
                                drop(stream);
                                continue;
                            };
                            let hub = Arc::clone(&self.hub);
                            let store = self.store.clone();
                            let cancel = self.cancel.clone();
                            let chain_id = self.chain_id;
                            let config = self.config.clone();
                            active_tasks.spawn(async move {
                                let _permit = permit;
                                handle_connection(stream, chain_id, store, hub, cancel, config).await;
                            });
                        }
                        Err(err) => {
                            warn!(error = %err, "Ethrex Streams accept error");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
                Some(_) = active_tasks.join_next(), if !active_tasks.is_empty() => {}
            }
        }

        // Allow active connection tasks a short grace period to flush shutdown/close, then abort.
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while active_tasks.join_next().await.is_some() {}
        })
        .await;
        active_tasks.abort_all();
        let _ = dispatcher_handle.await;

        self.listener.remove_owned_socket();
        Ok(())
    }
}

/// Bind the Ethrex Streams Unix domain socket at `socket_path` with default server timeouts.
#[cfg(unix)]
pub async fn bind_stream_server(
    socket_path: &Path,
    chain_id: u64,
    store: Store,
    hub: Arc<StreamHub>,
    cancel: CancellationToken,
) -> Result<BoundStreamServer, StreamBindError> {
    let listener = StreamListener::bind(socket_path).await?;
    Ok(BoundStreamServer::from_listener(
        listener, chain_id, store, hub, cancel,
    ))
}

/// Bind the Ethrex Streams Unix domain socket with explicit server configuration.
#[cfg(unix)]
pub async fn bind_stream_server_with_config(
    socket_path: &Path,
    chain_id: u64,
    store: Store,
    hub: Arc<StreamHub>,
    cancel: CancellationToken,
    config: StreamServerConfig,
) -> Result<BoundStreamServer, StreamBindError> {
    let listener = StreamListener::bind(socket_path).await?;
    Ok(BoundStreamServer::from_listener_with_config(
        listener, chain_id, store, hub, cancel, config,
    ))
}

#[cfg(unix)]
async fn write_ndjson_message(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    buf: &mut Vec<u8>,
    msg: &StreamControlMessage,
    timeout: Duration,
) -> io::Result<()> {
    tokio::time::timeout(timeout, async {
        buf.clear();
        serde_json::to_writer(&mut *buf, msg)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        buf.push(b'\n');
        writer.write_all(buf).await?;
        writer.flush().await?;
        if buf.capacity() > STREAM_CHUNK_BYTES {
            buf.clear();
            buf.shrink_to(STREAM_CHUNK_BYTES);
        }
        Ok(())
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "stream socket write timed out"))?
}

/// Streams a [`StreamEvent`] directly onto the Unix socket through a reusable `<= 64 KiB` chunk
/// buffer with incremental `MAX_WIRE_MESSAGE_BYTES` enforcement, cooperative runtime yielding, and
/// a hard `timeout` deadline.
#[cfg(unix)]
async fn write_stream_event(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    buf: &mut Vec<u8>,
    event: &StreamEvent,
    filter: StreamFilter,
    timeout: Duration,
) -> io::Result<()> {
    tokio::time::timeout(
        timeout,
        write_stream_event_with_limit(writer, buf, event, filter, MAX_WIRE_MESSAGE_BYTES),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "stream event write timed out"))?
}

#[cfg(unix)]
async fn read_bounded_line(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    max_bytes: usize,
    timeout: Duration,
) -> Result<String, (&'static str, String)> {
    let mut raw = Vec::new();
    let mut limited = reader.take((max_bytes as u64).saturating_add(1));
    let read_res = tokio::time::timeout(timeout, limited.read_until(b'\n', &mut raw)).await;
    match read_res {
        Err(_) => Err((
            "handshake_timeout",
            "timed out waiting for subscribe handshake line".to_string(),
        )),
        Ok(Err(err)) => Err(("io_error", format!("handshake read failed: {err}"))),
        Ok(Ok(0)) => Err((
            "empty_handshake",
            "connection closed before subscribe handshake".to_string(),
        )),
        Ok(Ok(_)) => {
            if raw.len() > max_bytes {
                return Err((
                    "handshake_too_large",
                    format!("handshake line exceeded {max_bytes} bytes"),
                ));
            }
            if !raw.ends_with(b"\n") {
                return Err((
                    "unterminated_handshake",
                    "subscribe handshake must be terminated by a newline".to_string(),
                ));
            }
            String::from_utf8(raw).map_err(|_| {
                (
                    "invalid_utf8",
                    "subscribe handshake must be valid UTF-8".to_string(),
                )
            })
        }
    }
}

#[cfg(unix)]
async fn handle_connection(
    stream: UnixStream,
    chain_id: u64,
    store: Store,
    hub: Arc<StreamHub>,
    cancel: CancellationToken,
    config: StreamServerConfig,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut write_buf = Vec::with_capacity(4096);

    let line = match read_bounded_line(
        &mut reader,
        MAX_HANDSHAKE_LINE_BYTES,
        config.handshake_timeout,
    )
    .await
    {
        Ok(line) => line,
        Err((code, message)) => {
            let _ = write_ndjson_message(
                &mut write_half,
                &mut write_buf,
                &StreamControlMessage::Error {
                    code,
                    message,
                    earliest_buffered_block: None,
                    head_block_number: None,
                },
                config.write_timeout,
            )
            .await;
            return;
        }
    };

    let req = match serde_json::from_str::<StreamSubscribeRequest>(line.trim()) {
        Ok(req) if req.msg_type == "subscribe" => req,
        Ok(req) => {
            let _ = write_ndjson_message(
                &mut write_half,
                &mut write_buf,
                &StreamControlMessage::Error {
                    code: "unsupported_request_type",
                    message: format!("expected type \"subscribe\", got \"{}\"", req.msg_type),
                    earliest_buffered_block: None,
                    head_block_number: None,
                },
                config.write_timeout,
            )
            .await;
            return;
        }
        Err(err) => {
            let _ = write_ndjson_message(
                &mut write_half,
                &mut write_buf,
                &StreamControlMessage::Error {
                    code: "invalid_handshake",
                    message: format!("invalid subscribe JSON: {err}"),
                    earliest_buffered_block: None,
                    head_block_number: None,
                },
                config.write_timeout,
            )
            .await;
            return;
        }
    };

    let filter = StreamFilter {
        include_receipts: req.include_receipts,
        include_logs: req.include_logs,
        include_state_diffs: req.include_state_diffs,
    };

    // Fail closed immediately if storage/dispatcher already latched indeterminate state, without
    // waiting up to 2 s on a potentially stalled dispatcher.
    if hub.is_indeterminate() {
        let _ = write_ndjson_message(
            &mut write_half,
            &mut write_buf,
            &StreamControlMessage::Error {
                code: "canonical_state_indeterminate",
                message: StreamSubscribeError::CanonicalStateIndeterminate.to_string(),
                earliest_buffered_block: None,
                head_block_number: None,
            },
            config.write_timeout,
        )
        .await;
        return;
    }

    // Wait for any already-committed FCU transition to reach the dispatcher so newly connected
    // subscribers never race an immediately preceding FCU commit. Fail closed on timeout instead
    // of acknowledging a stale head.
    if let Err(err) = hub.wait_until_caught_up(Duration::from_secs(2)).await {
        let _ = write_ndjson_message(
            &mut write_half,
            &mut write_buf,
            &StreamControlMessage::Error {
                code: "stream_catching_up",
                message: err.to_string(),
                earliest_buffered_block: None,
                head_block_number: None,
            },
            config.write_timeout,
        )
        .await;
        return;
    }

    // Fetch full `(BlockNumber, BlockHash)` identity so even a same-height reorg `(N, A) -> (N, B)`
    // between Store publication and stream ingestion fails closed rather than admitting a stale
    // subscription.
    let store_head = match store.try_get_latest_block_header() {
        Ok(header) => Some((header.number, header.hash())),
        Err(err) => {
            let _ = write_ndjson_message(
                &mut write_half,
                &mut write_buf,
                &StreamControlMessage::Error {
                    code: "canonical_state_unavailable",
                    message: format!("failed to read canonical head from store: {err}"),
                    earliest_buffered_block: None,
                    head_block_number: None,
                },
                config.write_timeout,
            )
            .await;
            return;
        }
    };
    let store_head_number = store_head.map(|(n, _)| n);
    let mut sub = match hub.subscribe(req.from_block, store_head) {
        Ok(sub) => sub,
        Err(StreamSubscribeError::MaxSubscribersReached { max_subscribers }) => {
            let _ = write_ndjson_message(
                &mut write_half,
                &mut write_buf,
                &StreamControlMessage::Error {
                    code: "max_subscribers_reached",
                    message: format!("maximum concurrent subscribers reached ({max_subscribers})"),
                    earliest_buffered_block: None,
                    head_block_number: store_head_number,
                },
                config.write_timeout,
            )
            .await;
            return;
        }
        Err(StreamSubscribeError::FromBlockOutOfRange {
            requested,
            earliest_buffered,
            head,
        }) => {
            let _ = write_ndjson_message(
                &mut write_half,
                &mut write_buf,
                &StreamControlMessage::Error {
                    code: "from_block_out_of_range",
                    message: format!(
                        "requested fromBlock {requested} is outside retained replay buffer"
                    ),
                    earliest_buffered_block: earliest_buffered,
                    head_block_number: head,
                },
                config.write_timeout,
            )
            .await;
            return;
        }
        Err(StreamSubscribeError::CatchUpTimeout) => {
            let _ = write_ndjson_message(
                &mut write_half,
                &mut write_buf,
                &StreamControlMessage::Error {
                    code: "stream_catching_up",
                    message: StreamSubscribeError::CatchUpTimeout.to_string(),
                    earliest_buffered_block: None,
                    head_block_number: store_head_number,
                },
                config.write_timeout,
            )
            .await;
            return;
        }
        Err(StreamSubscribeError::CanonicalStateIndeterminate) => {
            let _ = write_ndjson_message(
                &mut write_half,
                &mut write_buf,
                &StreamControlMessage::Error {
                    code: "canonical_state_indeterminate",
                    message: StreamSubscribeError::CanonicalStateIndeterminate.to_string(),
                    earliest_buffered_block: None,
                    head_block_number: None,
                },
                config.write_timeout,
            )
            .await;
            return;
        }
    };

    let ack = StreamControlMessage::Subscribed {
        version: STREAM_PROTOCOL_VERSION,
        chain_id,
        subscriber_id: sub.subscriber_id,
        head_block_number: sub.head_block_number,
        buffer_blocks: sub.buffer_blocks,
        replayed_events: sub.replayed.len(),
    };
    if write_ndjson_message(&mut write_half, &mut write_buf, &ack, config.write_timeout)
        .await
        .is_err()
    {
        return;
    }

    // Drain replay incrementally, dropping each `Arc<StreamEvent>` as soon as it is written so
    // replay references are never retained during the live receive loop.
    let mut replayed = std::mem::take(&mut sub.replayed).into_iter();
    while let Some(event) = replayed.next() {
        if cancel.is_cancelled() {
            return;
        }
        if sub.lagged.load(Ordering::Acquire) || hub.is_indeterminate() {
            // Release remaining replay events AND queued live events BEFORE writing `lagged`.
            drop(event);
            drop(replayed);
            sub.receiver.close();
            while sub.try_recv().is_ok() {}
            let head_block_number = if hub.is_indeterminate() {
                None
            } else {
                store.get_latest_block_number().ok()
            };
            let _ = write_ndjson_message(
                &mut write_half,
                &mut write_buf,
                &StreamControlMessage::Lagged {
                    reason: "subscriber fell behind bounded event queue or replay continuity reset; reconnect and resync",
                    head_block_number,
                },
                config.write_timeout,
            )
            .await;
            return;
        }
        let write_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            res = write_stream_event(
                &mut write_half,
                &mut write_buf,
                &event,
                filter,
                config.write_timeout,
            ) => res,
        };
        if write_res.is_err() {
            return;
        }
    }
    drop(replayed);

    // Live stream loop: monitor peer EOF/reset concurrently so idle disconnected clients release
    // their subscriber slot and admission permit immediately without waiting for the next block.
    let mut read_half = reader.into_inner();
    let mut peer_probe = [0u8; 64];
    loop {
        if sub.lagged.load(Ordering::Acquire) || hub.is_indeterminate() {
            // Release any queued events immediately before writing the lagged notice.
            sub.receiver.close();
            while sub.try_recv().is_ok() {}
            let head_block_number = if hub.is_indeterminate() {
                None
            } else {
                store.get_latest_block_number().ok()
            };
            let _ = write_ndjson_message(
                &mut write_half,
                &mut write_buf,
                &StreamControlMessage::Lagged {
                    reason: "subscriber fell behind bounded event queue or replay continuity reset; reconnect and resync",
                    head_block_number,
                },
                config.write_timeout,
            )
            .await;
            return;
        }

        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = hub.indeterminate_cancelled() => {
                // Storage/dispatcher latched indeterminate state: wake idle subscribers
                // immediately even if the dispatcher is stopped, drain queued events, send
                // `lagged` with `headBlockNumber: null`, and close.
                sub.receiver.close();
                while sub.try_recv().is_ok() {}
                let _ = write_ndjson_message(
                    &mut write_half,
                    &mut write_buf,
                    &StreamControlMessage::Lagged {
                        reason: "canonical storage state became indeterminate; reconnect after node recovery",
                        head_block_number: None,
                    },
                    config.write_timeout,
                )
                .await;
                return;
            }
            peer_res = read_half.read(&mut peer_probe) => {
                match peer_res {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        debug!(subscriber_id = sub.subscriber_id, "Closing stream after unexpected post-subscribe client data");
                        return;
                    }
                }
            }
            maybe_event = sub.recv() => {
                if sub.lagged.load(Ordering::Acquire) || hub.is_indeterminate() {
                    sub.receiver.close();
                    while sub.try_recv().is_ok() {}
                    let head_block_number = if hub.is_indeterminate() {
                        None
                    } else {
                        store.get_latest_block_number().ok()
                    };
                    let _ = write_ndjson_message(
                        &mut write_half,
                        &mut write_buf,
                        &StreamControlMessage::Lagged {
                            reason: "subscriber fell behind bounded event queue or replay continuity reset; reconnect and resync",
                            head_block_number,
                        },
                        config.write_timeout,
                    )
                    .await;
                    return;
                }
                match maybe_event {
                    Some(event) => {
                        let write_res = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return,
                            res = write_stream_event(
                                &mut write_half,
                                &mut write_buf,
                                &event,
                                filter,
                                config.write_timeout,
                            ) => res,
                        };
                        if write_res.is_err() {
                            return;
                        }
                    }
                    None => {
                        return;
                    }
                }
            }
        }
    }
}

/// Non-Unix compile stub.
#[cfg(not(unix))]
pub struct StreamListener {
    path: PathBuf,
}

#[cfg(not(unix))]
impl StreamListener {
    pub async fn bind(path: &Path) -> Result<Self, StreamBindError> {
        Err(StreamBindError {
            path: path.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::Unsupported,
                "Ethrex Streams Unix domain socket server is only supported on Unix platforms",
            ),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Non-Unix compile stub.
#[cfg(not(unix))]
pub struct BoundStreamServer;

#[cfg(not(unix))]
impl BoundStreamServer {
    pub fn from_listener(
        _listener: StreamListener,
        _chain_id: u64,
        _store: Store,
        _hub: Arc<StreamHub>,
        _cancel: CancellationToken,
    ) -> Self {
        Self
    }

    pub async fn serve(self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Ethrex Streams Unix domain socket server is only supported on Unix platforms",
        ))
    }
}

#[cfg(not(unix))]
pub async fn bind_stream_server(
    socket_path: &Path,
    _chain_id: u64,
    _store: Store,
    _hub: Arc<StreamHub>,
    _cancel: CancellationToken,
) -> Result<BoundStreamServer, StreamBindError> {
    Err(StreamBindError {
        path: socket_path.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::Unsupported,
            "Ethrex Streams Unix domain socket server is only supported on Unix platforms",
        ),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    use bytes::Bytes;
    use ethrex_blockchain::{
        Blockchain,
        fork_choice::{apply_fork_choice, apply_fork_choice_with_deep_reorg},
        payload::{BuildPayloadArgs, create_payload},
        streams::{StreamBlockData, StreamHubConfig},
    };
    use ethrex_common::{
        Address, H256, U256,
        types::{
            Block, BlockBody, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction,
            ELASTICITY_MULTIPLIER, Genesis, GenesisAccount, Transaction, TxKind, TxType,
        },
        utils::keccak,
    };
    use ethrex_rlp::encode::PayloadRLPEncode;
    use ethrex_storage::{EngineType, Store};
    use secp256k1::SecretKey;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    async fn read_json_line(reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>) -> Value {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("read_line timeout")
            .expect("read_line io");
        assert!(n > 0, "unexpected EOF while waiting for stream NDJSON line");
        serde_json::from_str(line.trim()).expect("valid stream JSON line")
    }

    async fn connect_and_subscribe(
        sock: &Path,
        handshake: Value,
    ) -> (
        BufReader<tokio::net::unix::OwnedReadHalf>,
        tokio::net::unix::OwnedWriteHalf,
        Value,
    ) {
        let stream = UnixStream::connect(sock)
            .await
            .expect("connect stream sock");
        let (rh, mut wh) = stream.into_split();
        let mut line = handshake.to_string();
        line.push('\n');
        wh.write_all(line.as_bytes())
            .await
            .expect("write handshake");
        wh.flush().await.expect("flush handshake");
        let mut reader = BufReader::new(rh);
        let ack = read_json_line(&mut reader).await;
        (reader, wh, ack)
    }

    async fn make_signed_chain_setup() -> (Store, Arc<Blockchain>, SecretKey, Address, Address) {
        let sk = SecretKey::from_slice(&[0x11; 32]).expect("secret key");
        let public = sk.public_key(secp256k1::SECP256K1);
        let sender = Address::from(keccak(&public.serialize_uncompressed()[1..]));
        let contract = Address::repeat_byte(0x42);
        // Runtime code: PUSH1 0x01 PUSH1 0x01 SSTORE + LOG1(0, 0, topic=0xaa) + STOP
        let code = Bytes::from_static(&[
            0x60, 0x01, 0x60, 0x01, 0x55, 0x60, 0xaa, 0x60, 0x00, 0x60, 0x00, 0xa1, 0x00,
        ]);

        let mut genesis = Genesis::default();
        genesis.config.chain_id = 1;
        genesis.config.london_block = Some(0);
        genesis.config.shanghai_time = Some(0);
        genesis.config.cancun_time = Some(0);
        genesis.gas_limit = 30_000_000;
        genesis.timestamp = 1_700_000_000;
        genesis.base_fee_per_gas = Some(1_000_000_000);
        genesis.alloc.insert(
            sender,
            GenesisAccount {
                balance: U256::from(100u64) * U256::exp10(18),
                nonce: 0,
                code: Bytes::new(),
                storage: BTreeMap::new(),
            },
        );
        genesis.alloc.insert(
            contract,
            GenesisAccount {
                balance: U256::zero(),
                nonce: 1,
                code,
                storage: BTreeMap::new(),
            },
        );

        let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
        store
            .add_initial_state(genesis)
            .await
            .expect("init genesis");
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        (store, blockchain, sk, sender, contract)
    }

    async fn build_and_add_block(
        store: &Store,
        blockchain: &Blockchain,
        parent: &BlockHeader,
        timestamp: u64,
        coinbase: Address,
        txs: Vec<Transaction>,
    ) -> Block {
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp,
            fee_recipient: coinbase,
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::zero()),
            slot_number: None,
            version: 3,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let template = create_payload(&args, store, Bytes::new()).expect("create payload");
        let block = blockchain
            .build_payload_with_transactions(template, txs)
            .expect("build payload")
            .payload;
        blockchain.add_block(block.clone()).expect("add block");
        block
    }

    fn sign_call_tx(sk: &SecretKey, nonce: u64, to: Address, value: u64) -> Transaction {
        let mut tx = EIP1559Transaction {
            chain_id: 1,
            nonce,
            max_priority_fee_per_gas: U256::from(1_000_000_000_u64),
            max_fee_per_gas: U256::from(5_000_000_000_u64),
            gas_limit: 100_000,
            to: TxKind::Call(to),
            value: U256::from(value),
            ..Default::default()
        };
        let mut payload = vec![TxType::EIP1559 as u8];
        payload.extend(tx.encode_payload_to_vec());
        let message = secp256k1::Message::from_digest(keccak(payload).0);
        let (recovery_id, signature) = secp256k1::SECP256K1
            .sign_ecdsa_recoverable(&message, sk)
            .serialize_compact();
        tx.signature_r = U256::from_big_endian(&signature[..32]);
        tx.signature_s = U256::from_big_endian(&signature[32..]);
        tx.signature_y_parity = U256::from(i32::from(recovery_id));
        Transaction::EIP1559Transaction(tx)
    }

    #[tokio::test]
    async fn disabled_stream_hub_is_none_with_zero_overhead() {
        let (store, blockchain, sk, _sender, contract) = make_signed_chain_setup().await;
        assert!(blockchain.stream_hub().is_none());
        let genesis_hdr = store.get_block_header(0).unwrap().unwrap();
        let b1 = build_and_add_block(
            &store,
            &blockchain,
            &genesis_hdr,
            genesis_hdr.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![sign_call_tx(&sk, 0, contract, 0)],
        )
        .await;
        apply_fork_choice_with_deep_reorg(&blockchain, b1.hash(), b1.hash(), H256::zero())
            .await
            .expect("fcu block 1");
        assert_eq!(store.get_latest_block_number().unwrap(), 1);
    }

    #[tokio::test]
    async fn streams_canonical_commits_reorg_replay_live_seq4_and_filters_end_to_end() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock = tmp.path().join("ethrex-stream.sock");

        let (store, blockchain, sk, _sender, contract) = make_signed_chain_setup().await;
        let hub = Arc::new(StreamHub::new(StreamHubConfig {
            buffer_blocks: 32,
            max_subscribers: 8,
            subscriber_queue_capacity: 32,
            max_staged_blocks: 32,
            ..StreamHubConfig::default()
        }));
        blockchain
            .enable_stream_hub(Arc::clone(&hub))
            .expect("enable stream hub");

        let cancel = CancellationToken::new();
        let server = bind_stream_server(&sock, 1, store.clone(), Arc::clone(&hub), cancel.clone())
            .await
            .expect("bind stream server");

        // Verify socket permissions are strictly 0600 (even before accept).
        let mode = std::fs::symlink_metadata(&sock)
            .expect("socket metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "stream socket must have 0600 permissions");

        // Second bind while live MUST fail with AddrInUse (never unlink live socket).
        let live_err =
            bind_stream_server(&sock, 1, store.clone(), Arc::clone(&hub), cancel.clone())
                .await
                .err()
                .expect("live socket must reject second bind");
        assert_eq!(live_err.source.kind(), io::ErrorKind::AddrInUse);

        let serve_handle = tokio::spawn(server.serve());

        // Subscriber 1: full stream (receipts + logs + state diffs).
        let (mut r_full, _w_full, ack1) =
            connect_and_subscribe(&sock, json!({"type": "subscribe"})).await;
        assert_eq!(ack1["type"], "subscribed");
        assert_eq!(ack1["version"], STREAM_PROTOCOL_VERSION);
        assert_eq!(ack1["chainId"], 1);
        assert_eq!(ack1["replayedEvents"], 0);

        // Subscriber 2: logs only (receipts=false, stateDiffs=false).
        let (mut r_logs, _w_logs, ack2) = connect_and_subscribe(
            &sock,
            json!({
                "type": "subscribe",
                "includeReceipts": false,
                "includeLogs": true,
                "includeStateDiffs": false
            }),
        )
        .await;
        assert_eq!(ack2["type"], "subscribed");

        // Execute & FCU canonical blocks 1a (with SSTORE + LOG1 tx) and 2a.
        let genesis_hdr = store.get_block_header(0).unwrap().unwrap();
        let b1a = build_and_add_block(
            &store,
            &blockchain,
            &genesis_hdr,
            genesis_hdr.timestamp + 12,
            Address::repeat_byte(0x0a),
            vec![sign_call_tx(&sk, 0, contract, 0)],
        )
        .await;
        apply_fork_choice_with_deep_reorg(&blockchain, b1a.hash(), H256::zero(), H256::zero())
            .await
            .expect("fcu 1a");

        let ev1 = read_json_line(&mut r_full).await;
        assert_eq!(ev1["type"], "chain_committed");
        assert_eq!(ev1["seq"], 1);
        assert_eq!(ev1["blocks"][0]["number"], 1);
        assert_eq!(ev1["blocks"][0]["hash"], format!("{:#x}", b1a.hash()));
        assert_eq!(ev1["blocks"][0]["transactionCount"], 1);
        assert_eq!(ev1["blocks"][0]["receipts"][0]["succeeded"], true);
        assert_eq!(
            ev1["blocks"][0]["logs"][0]["address"],
            format!("{contract:#x}")
        );
        let diffs = ev1["blocks"][0]["stateDiffs"]
            .as_array()
            .expect("stateDiffs present");
        assert!(
            diffs
                .iter()
                .any(|d| d["address"] == format!("{contract:#x}")
                    && !d["storage"].as_object().unwrap().is_empty()),
            "expected contract storage diff in stateDiffs, got: {diffs:?}"
        );

        let ev1_logs = read_json_line(&mut r_logs).await;
        assert_eq!(ev1_logs["type"], "chain_committed");
        assert!(ev1_logs["blocks"][0].get("receipts").is_none());
        assert!(ev1_logs["blocks"][0].get("stateDiffs").is_none());
        assert_eq!(ev1_logs["blocks"][0]["logs"].as_array().unwrap().len(), 1);

        let b2a = build_and_add_block(
            &store,
            &blockchain,
            &b1a.header,
            b1a.header.timestamp + 12,
            Address::repeat_byte(0x0a),
            vec![],
        )
        .await;
        apply_fork_choice_with_deep_reorg(&blockchain, b2a.hash(), H256::zero(), H256::zero())
            .await
            .expect("fcu 2a");
        let ev2 = read_json_line(&mut r_full).await;
        assert_eq!(ev2["type"], "chain_committed");
        assert_eq!(ev2["seq"], 2);
        assert_eq!(ev2["blocks"][0]["number"], 2);
        let _ = read_json_line(&mut r_logs).await;

        // Trigger a REAL reorg: build fork B off genesis (1b -> 2b -> 3b) and FCU to 3b!
        let b1b = build_and_add_block(
            &store,
            &blockchain,
            &genesis_hdr,
            genesis_hdr.timestamp + 13,
            Address::repeat_byte(0x0b),
            vec![],
        )
        .await;
        let b2b = build_and_add_block(
            &store,
            &blockchain,
            &b1b.header,
            b1b.header.timestamp + 12,
            Address::repeat_byte(0x0b),
            vec![],
        )
        .await;
        let b3b = build_and_add_block(
            &store,
            &blockchain,
            &b2b.header,
            b2b.header.timestamp + 12,
            Address::repeat_byte(0x0b),
            vec![],
        )
        .await;
        apply_fork_choice_with_deep_reorg(&blockchain, b3b.hash(), H256::zero(), H256::zero())
            .await
            .expect("fcu reorg to 3b");

        let ev3 = read_json_line(&mut r_full).await;
        assert_eq!(ev3["type"], "chain_reorged");
        assert_eq!(ev3["seq"], 3);
        assert_eq!(ev3["commonAncestorNumber"], 0);
        assert_eq!(
            ev3["commonAncestorHash"],
            format!("{:#x}", genesis_hdr.hash())
        );
        let reverted = ev3["reverted"].as_array().expect("reverted array");
        assert_eq!(reverted.len(), 2);
        assert_eq!(reverted[0]["number"], 2);
        assert_eq!(reverted[0]["hash"], format!("{:#x}", b2a.hash()));
        assert_eq!(reverted[1]["number"], 1);
        assert_eq!(reverted[1]["hash"], format!("{:#x}", b1a.hash()));
        assert_eq!(reverted[1]["logs"].as_array().unwrap().len(), 1);

        let committed = ev3["committed"].as_array().expect("committed array");
        assert_eq!(committed.len(), 3);
        assert_eq!(committed[0]["number"], 1);
        assert_eq!(committed[0]["hash"], format!("{:#x}", b1b.hash()));
        assert_eq!(committed[1]["number"], 2);
        assert_eq!(committed[1]["hash"], format!("{:#x}", b2b.hash()));
        assert_eq!(committed[2]["number"], 3);
        assert_eq!(committed[2]["hash"], format!("{:#x}", b3b.hash()));
        let _ = read_json_line(&mut r_logs).await;

        // Subscriber 3: replay fromBlock = 2 (replays seq 2 + seq 3, then receives LIVE seq 4!).
        let (mut r_replay, _w_replay, ack3) =
            connect_and_subscribe(&sock, json!({"type": "subscribe", "fromBlock": 2})).await;
        assert_eq!(ack3["type"], "subscribed");
        assert_eq!(ack3["replayedEvents"], 2);
        let rep1 = read_json_line(&mut r_replay).await;
        assert_eq!(rep1["seq"], 2);
        let rep2 = read_json_line(&mut r_replay).await;
        assert_eq!(rep2["seq"], 3);
        assert_eq!(rep2["type"], "chain_reorged");

        // Publish live block 4b and prove seamless replay -> live handoff at seq 4!
        let b4b = build_and_add_block(
            &store,
            &blockchain,
            &b3b.header,
            b3b.header.timestamp + 12,
            Address::repeat_byte(0x0b),
            vec![],
        )
        .await;
        apply_fork_choice_with_deep_reorg(&blockchain, b4b.hash(), H256::zero(), H256::zero())
            .await
            .expect("fcu 4b");
        let live4_replay = read_json_line(&mut r_replay).await;
        assert_eq!(live4_replay["type"], "chain_committed");
        assert_eq!(live4_replay["seq"], 4);
        assert_eq!(live4_replay["blocks"][0]["number"], 4);
        assert_eq!(
            live4_replay["blocks"][0]["hash"],
            format!("{:#x}", b4b.hash())
        );
        let live4_full = read_json_line(&mut r_full).await;
        assert_eq!(live4_full["seq"], 4);

        // Out-of-range fromBlock = 0 AND future fromBlock = 99 (> head+1) both fail closed!
        let (_r_err, _w_err, err_ack) =
            connect_and_subscribe(&sock, json!({"type": "subscribe", "fromBlock": 0})).await;
        assert_eq!(err_ack["type"], "error");
        assert_eq!(err_ack["code"], "from_block_out_of_range");
        assert_eq!(err_ack["earliestBufferedBlock"], 1);

        let (_r_fut, _w_fut, fut_ack) =
            connect_and_subscribe(&sock, json!({"type": "subscribe", "fromBlock": 99})).await;
        assert_eq!(fut_ack["type"], "error");
        assert_eq!(fut_ack["code"], "from_block_out_of_range");

        // Graceful shutdown cleans up socket file.
        cancel.cancel();
        serve_handle.await.expect("serve join").expect("serve ok");
        assert!(!sock.exists(), "socket file should be removed on shutdown");
    }

    #[tokio::test]
    async fn slow_subscriber_idle_disconnect_and_external_invalidation_work_cleanly() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock = tmp.path().join("lag.sock");
        let (store, blockchain, _sk, _sender, _contract) = make_signed_chain_setup().await;

        let hub = Arc::new(StreamHub::new(StreamHubConfig {
            buffer_blocks: 32,
            max_subscribers: 2,
            subscriber_queue_capacity: 2,
            max_staged_blocks: 16,
            ..StreamHubConfig::default()
        }));
        blockchain
            .enable_stream_hub(Arc::clone(&hub))
            .expect("enable stream hub");

        let cancel = CancellationToken::new();
        let server = bind_stream_server_with_config(
            &sock,
            1,
            store.clone(),
            Arc::clone(&hub),
            cancel.clone(),
            StreamServerConfig {
                handshake_timeout: Duration::from_secs(2),
                write_timeout: Duration::from_secs(2),
                max_connections: 4,
            },
        )
        .await
        .expect("bind");
        let serve_handle = tokio::spawn(server.serve());

        // Connect 2 subscribers (filling max_subscribers = 2).
        let (mut r1, _w1, ack1) = connect_and_subscribe(&sock, json!({"type": "subscribe"})).await;
        assert_eq!(ack1["type"], "subscribed");
        let (r2, w2, ack2) = connect_and_subscribe(&sock, json!({"type": "subscribe"})).await;
        assert_eq!(ack2["type"], "subscribed");

        // 3rd subscriber MUST fail closed with `max_subscribers_reached`.
        let (_r3, _w3, ack3) = connect_and_subscribe(&sock, json!({"type": "subscribe"})).await;
        assert_eq!(ack3["type"], "error");
        assert_eq!(ack3["code"], "max_subscribers_reached");

        // Idle disconnect of subscriber 2 MUST release its hub slot promptly with ZERO new blocks!
        drop(r2);
        drop(w2);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if hub.active_subscriber_count() == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("idle disconnect must release subscriber slot promptly");

        // Re-subscribe cleanly into the freed slot, then test slow-subscriber lag isolation.
        let (r_slow, _w_slow, ack_slow) =
            connect_and_subscribe(&sock, json!({"type": "subscribe"})).await;
        assert_eq!(ack_slow["type"], "subscribed");

        // Publish 20 blocks rapidly without draining `r_slow` (publisher MUST NOT block!).
        let start = std::time::Instant::now();
        for n in 1..=20u64 {
            let mut hdr = BlockHeader {
                number: n,
                timestamp: 1_700_000_000 + n * 12,
                ..Default::default()
            };
            hdr.extra_data = Bytes::from(n.to_be_bytes().to_vec());
            let block = Block::new(hdr, BlockBody::empty());
            let data = Arc::new(
                StreamBlockData::from_executed(&block, Vec::new(), Some(Vec::new()))
                    .expect("matching tx/receipt count"),
            );
            hub.publish_resolved_commit(vec![data]);
        }
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "publisher must stay strictly non-blocking"
        );

        // `r1` eventually receives `lagged` cleanly.
        let mut saw_lagged = false;
        for _ in 0..30 {
            let mut line = String::new();
            let n = tokio::time::timeout(Duration::from_secs(2), r1.read_line(&mut line))
                .await
                .expect("read timeout")
                .expect("read io");
            if n == 0 {
                break;
            }
            let v: Value = serde_json::from_str(line.trim()).expect("valid json");
            if v["type"] == "lagged" {
                saw_lagged = true;
                break;
            }
        }
        assert!(
            saw_lagged,
            "slow subscriber must receive explicit lagged notice"
        );
        drop(r_slow);

        cancel.cancel();
        serve_handle.await.expect("serve join").expect("serve ok");
    }

    #[tokio::test]
    async fn external_canonical_mutation_invalidates_live_subscribers_fail_closed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock = tmp.path().join("ext.sock");
        let (store, blockchain, _sk, _sender, _contract) = make_signed_chain_setup().await;
        let hub = Arc::new(StreamHub::new(StreamHubConfig::default()));
        blockchain
            .enable_stream_hub(Arc::clone(&hub))
            .expect("enable stream hub");

        let cancel = CancellationToken::new();
        let server = bind_stream_server(&sock, 1, store.clone(), Arc::clone(&hub), cancel.clone())
            .await
            .expect("bind");
        let serve_handle = tokio::spawn(server.serve());

        let (mut r_ext, _w_ext, ack_ext) =
            connect_and_subscribe(&sock, json!({"type": "subscribe"})).await;
        assert_eq!(ack_ext["type"], "subscribed");
        assert_eq!(ack_ext["headBlockNumber"], 0);

        let genesis_hdr = store.get_block_header(0).unwrap().unwrap();
        let b1 = build_and_add_block(
            &store,
            &blockchain,
            &genesis_hdr,
            genesis_hdr.timestamp + 12,
            Address::repeat_byte(0xee),
            vec![],
        )
        .await;
        // Raw `apply_fork_choice` (passes `None` blockchain hook) -> Store external hook fires!
        apply_fork_choice(&store, b1.hash(), H256::zero(), H256::zero(), None)
            .await
            .expect("raw apply_fork_choice");
        let ext_msg = read_json_line(&mut r_ext).await;
        assert_eq!(
            ext_msg["type"], "lagged",
            "external canonical mutation must fail closed and notify live subscribers"
        );

        cancel.cancel();
        serve_handle.await.expect("serve join").expect("serve ok");
    }

    #[tokio::test]
    async fn stale_socket_is_replaced_and_non_socket_and_symlink_are_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (store, _blockchain, _sk, _sender, _contract) = make_signed_chain_setup().await;
        let hub = Arc::new(StreamHub::new(StreamHubConfig::default()));
        let cancel = CancellationToken::new();

        // 1. Non-socket regular file MUST be refused (and left untouched!).
        let regular = tmp.path().join("regular.txt");
        std::fs::write(&regular, b"do not delete").expect("write regular file");
        let err = bind_stream_server(&regular, 1, store.clone(), Arc::clone(&hub), cancel.clone())
            .await
            .err()
            .expect("must refuse regular file");
        assert_eq!(err.source.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&regular).unwrap(), b"do not delete");

        // 2. Symlink MUST be refused (even if pointing to a nonexistent or socket target).
        let symlink_path = tmp.path().join("link.sock");
        std::os::unix::fs::symlink(&regular, &symlink_path).expect("create symlink");
        let sym_err = bind_stream_server(
            &symlink_path,
            1,
            store.clone(),
            Arc::clone(&hub),
            cancel.clone(),
        )
        .await
        .err()
        .expect("must refuse symlink");
        assert_eq!(sym_err.source.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&regular).unwrap(), b"do not delete");

        // 3. Stale Unix socket (bound then dropped without unlink) MUST be replaced atomically.
        let stale = tmp.path().join("stale.sock");
        {
            let _std_listener =
                std::os::unix::net::UnixListener::bind(&stale).expect("create stale sock");
        }
        assert!(stale.exists());
        let bound = bind_stream_server(&stale, 1, store, hub, cancel)
            .await
            .expect("stale socket should be replaced cleanly");
        assert_eq!(bound.socket_path(), stale.as_path());
        drop(bound);
        assert!(!stale.exists(), "Drop must clean up owned socket inode");

        // 4. Pre-existing overly permissive lockfile MUST be tightened to 0600 on reuse (P2-01).
        let lock_path = stream_socket_lock_path(&stale).expect("lock path");
        std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o644))
            .expect("loosen lockfile perms");
        let rebound = StreamListener::bind(&stale)
            .await
            .expect("rebind must succeed and tighten lockfile permissions");
        let lock_mode = std::fs::symlink_metadata(&lock_path)
            .expect("lockfile metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(lock_mode, 0o600, "reused lockfile must be chmod 0600");
        drop(rebound);
        assert!(!stale.exists(), "Drop must remove rebound socket");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_binds_on_stale_socket_allow_strictly_one_winner() {
        // Multi-threaded regression test for Round 8 P1-01 & Round 9 P2-02: run 5 rounds of
        // 8-way concurrent `StreamListener::bind` races against a stale socket across 4 OS
        // worker threads, proving strictly one winner succeeds, 7 fail with `AddrInUse`, and the
        // winning listener accepts connections on the configured pathname.
        let tmp = tempfile::tempdir().expect("tempdir");
        for round in 0..5usize {
            let race_stale = tmp.path().join(format!("race-stale-{round}.sock"));
            {
                let _std_listener =
                    std::os::unix::net::UnixListener::bind(&race_stale).expect("create race stale");
            }
            assert!(race_stale.exists());
            let barrier = Arc::new(tokio::sync::Barrier::new(8));
            let mut handles = Vec::new();
            for _ in 0..8 {
                let p = race_stale.clone();
                let b = Arc::clone(&barrier);
                handles.push(tokio::spawn(async move {
                    b.wait().await;
                    StreamListener::bind(&p).await
                }));
            }
            let mut winners = Vec::new();
            let mut addr_in_use = 0usize;
            for h in handles {
                match h.await.expect("bind task join") {
                    Ok(listener) => winners.push(listener),
                    Err(err) => {
                        assert_eq!(
                            err.source.kind(),
                            io::ErrorKind::AddrInUse,
                            "losing concurrent binder must fail with AddrInUse, got: {err}"
                        );
                        addr_in_use += 1;
                    }
                }
            }
            assert_eq!(winners.len(), 1, "exactly one concurrent bind may win");
            assert_eq!(
                addr_in_use, 7,
                "all other concurrent binds must get AddrInUse"
            );

            // Prove the single winning listener is actually reachable through `race_stale`.
            let winner = winners.pop().unwrap();
            let accept_fut = winner.listener.accept();
            let connect_fut = UnixStream::connect(&race_stale);
            let (acc, conn) = tokio::join!(accept_fut, connect_fut);
            acc.expect("winning listener must accept client");
            conn.expect("client must reach winning listener");
            drop(winner);
            assert!(!race_stale.exists(), "Drop must remove winning socket");
        }
    }

    #[tokio::test]
    async fn wire_account_update_preserves_removed_storage_cold_null_diffs_and_bounded_chunk_cap() {
        // Account recreated in place: `removed == false`, `removed_storage == true` with a new
        // slot written after storage reset (regression for R2-P1-05), plus a >256 KiB log payload
        // proving `AsyncBoundedJsonWriter` keeps its reusable buffer strictly `<= 64 KiB` and
        // enforces `max_bytes` incrementally fail-closed!
        let mut upd = AccountUpdate::new(Address::repeat_byte(0x99));
        upd.removed = false;
        upd.removed_storage = true;
        upd.added_storage
            .insert(H256::from_low_u64_be(7), U256::from(42u64));

        let block_with_tx = Block::new(
            BlockHeader::default(),
            BlockBody {
                transactions: vec![Transaction::EIP1559Transaction(
                    EIP1559Transaction::default(),
                )],
                ..BlockBody::empty()
            },
        );
        let big_log_receipt = vec![ethrex_common::types::Receipt {
            tx_type: TxType::EIP1559,
            succeeded: true,
            cumulative_gas_used: 21_000,
            logs: vec![ethrex_common::types::Log {
                address: Address::repeat_byte(0xaa),
                topics: vec![H256::from_low_u64_be(1)],
                data: Bytes::from(vec![0xef; 160 * 1024]),
            }],
            frame_receipts: None,
            payer: None,
        }];
        let data = Arc::new(
            StreamBlockData::from_executed(&block_with_tx, big_log_receipt, Some(vec![upd]))
                .expect("matching tx/receipt count"),
        );
        let event = StreamEvent::ChainCommitted {
            seq: 1,
            blocks: vec![data],
        };

        let mut sink = Vec::new();
        let mut chunk_buf = Vec::with_capacity(4096);
        write_stream_event_with_limit(
            &mut sink,
            &mut chunk_buf,
            &event,
            StreamFilter {
                include_receipts: true,
                include_logs: true,
                include_state_diffs: true,
            },
            MAX_WIRE_MESSAGE_BYTES,
        )
        .await
        .expect("stream large event");

        assert!(
            sink.len() > 320 * 1024,
            "expected >320 KiB serialized event, got {} bytes",
            sink.len()
        );
        assert!(
            chunk_buf.capacity() <= STREAM_CHUNK_BYTES,
            "reusable chunk buffer exceeded 64 KiB cap: {}",
            chunk_buf.capacity()
        );
        assert_eq!(sink.last(), Some(&b'\n'));

        let parsed: Value = serde_json::from_slice(&sink).expect("valid RFC 8259 NDJSON");
        assert!(parsed["blocks"][0]["receipts"][0]["txHash"].is_string());
        assert!(parsed["blocks"][0]["logs"][0]["txHash"].is_string());
        let diff0 = &parsed["blocks"][0]["stateDiffs"][0];
        assert_eq!(diff0["removed"], false);
        assert_eq!(diff0["removedStorage"], true);
        assert_eq!(
            diff0["storage"][format!("{:#x}", H256::from_low_u64_be(7))],
            "0x2a"
        );

        // Enforcing a tight `max_bytes` limit (16 KiB) MUST fail closed with `InvalidData`!
        let mut limited_sink = Vec::new();
        let err = write_stream_event_with_limit(
            &mut limited_sink,
            &mut chunk_buf,
            &event,
            StreamFilter {
                include_receipts: true,
                include_logs: true,
                include_state_diffs: true,
            },
            16 * 1024,
        )
        .await
        .expect_err("oversized event must fail closed");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            limited_sink.len() <= 16 * 1024,
            "failed frame must never flush past max_bytes"
        );

        // Cold-store fallback (`account_updates == None`) must emit `"stateDiffs": null` when
        // `includeStateDiffs` is true, rather than conflating unavailable diffs with `[]`.
        let empty_block = Block::new(BlockHeader::default(), BlockBody::empty());
        let cold_data = Arc::new(
            StreamBlockData::from_executed(&empty_block, Vec::new(), None)
                .expect("empty block valid"),
        );
        let cold_event = StreamEvent::ChainCommitted {
            seq: 2,
            blocks: vec![cold_data],
        };
        let mut cold_sink = Vec::new();
        write_stream_event_with_limit(
            &mut cold_sink,
            &mut chunk_buf,
            &cold_event,
            StreamFilter {
                include_receipts: false,
                include_logs: false,
                include_state_diffs: true,
            },
            MAX_WIRE_MESSAGE_BYTES,
        )
        .await
        .expect("stream cold fallback event");
        let cold_json: Value = serde_json::from_slice(&cold_sink).expect("valid cold JSON");
        assert!(cold_json["blocks"][0].get("stateDiffs").is_some());
        assert!(cold_json["blocks"][0]["stateDiffs"].is_null());
    }

    #[tokio::test]
    async fn four_stalled_writers_do_not_starve_or_disconnect_healthy_subscriber() {
        // Regression test for R5-P1-02 / R6-P1-01 / R7-P1-01..03: with chunked 64 KiB streaming
        // and zero shared encoder/frame semaphores, 4 completely stalled non-reading subscribers
        // with full kernel socket buffers cannot slow, starve, or pre-empt an actively draining
        // healthy subscriber receiving 10 large ~256 KiB NDJSON events!
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock = tmp.path().join("starve.sock");
        let (store, _blockchain, _sk, _sender, _contract) = make_signed_chain_setup().await;
        let hub = Arc::new(StreamHub::new(StreamHubConfig {
            buffer_blocks: 64,
            max_subscribers: 16,
            subscriber_queue_capacity: 64,
            ..StreamHubConfig::default()
        }));

        let cancel = CancellationToken::new();
        let server = bind_stream_server_with_config(
            &sock,
            1,
            store,
            Arc::clone(&hub),
            cancel.clone(),
            StreamServerConfig {
                handshake_timeout: Duration::from_secs(2),
                write_timeout: Duration::from_secs(2),
                max_connections: 16,
            },
        )
        .await
        .expect("bind");
        let serve_handle = tokio::spawn(server.serve());

        // Connect 4 stalled subscribers that NEVER read after their ack.
        let mut stalled = Vec::new();
        for _ in 0..4 {
            let (r, w, ack) = connect_and_subscribe(&sock, json!({"type": "subscribe"})).await;
            assert_eq!(ack["type"], "subscribed");
            stalled.push((r, w));
        }

        // Connect 1 healthy subscriber that actively drains every event.
        let (mut r_healthy, _w_healthy, ack_healthy) =
            connect_and_subscribe(&sock, json!({"type": "subscribe"})).await;
        assert_eq!(ack_healthy["type"], "subscribed");

        // Publish 10 blocks with 128 KiB raw log payloads (~256 KiB hex JSON each) so the 4
        // stalled readers saturate kernel socket buffers while the healthy subscriber drains all
        // 10 cleanly with zero disconnect or stalls.
        for n in 1..=10u64 {
            let mut hdr = BlockHeader {
                number: n,
                timestamp: 1_700_000_000 + n * 12,
                ..Default::default()
            };
            hdr.extra_data = Bytes::from(n.to_be_bytes().to_vec());
            let block = Block::new(
                hdr,
                BlockBody {
                    transactions: vec![Transaction::EIP1559Transaction(
                        EIP1559Transaction::default(),
                    )],
                    ..BlockBody::empty()
                },
            );
            let receipt = vec![ethrex_common::types::Receipt {
                tx_type: TxType::EIP1559,
                succeeded: true,
                cumulative_gas_used: 21_000,
                logs: vec![ethrex_common::types::Log {
                    address: Address::repeat_byte(0xab),
                    topics: vec![],
                    data: Bytes::from(vec![0xcd; 128 * 1024]),
                }],
                frame_receipts: None,
                payer: None,
            }];
            let data = Arc::new(
                StreamBlockData::from_executed(&block, receipt, Some(Vec::new()))
                    .expect("matching tx/receipt count"),
            );
            hub.publish_resolved_commit(vec![data]);

            let ev = read_json_line(&mut r_healthy).await;
            assert_eq!(ev["type"], "chain_committed");
            assert_eq!(ev["seq"], n);
        }

        drop(stalled);
        cancel.cancel();
        serve_handle.await.expect("serve join").expect("serve ok");
    }

    #[tokio::test]
    async fn indeterminate_latch_wakes_idle_subscriber_immediately_even_without_dispatcher() {
        // Regression test for R5-P1-01 & R6-P2-01: with NO dispatcher task running, cancelling the
        // hub's sticky indeterminate latch MUST wake an idle subscriber within 500 ms with
        // `lagged` (`headBlockNumber: null`) and immediately reject new handshakes without waiting.
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock = tmp.path().join("indet.sock");
        let (store, _blockchain, _sk, _sender, _contract) = make_signed_chain_setup().await;
        let hub = Arc::new(StreamHub::new(StreamHubConfig::default()));
        let cancel = CancellationToken::new();

        // Bind listener directly and accept 2 connections WITHOUT spawning `run_dispatcher`!
        let listener = StreamListener::bind(&sock).await.expect("bind");
        let hub_srv = Arc::clone(&hub);
        let store_srv = store.clone();
        let cancel_srv = cancel.clone();
        let accept_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (stream, _) = listener.listener.accept().await.expect("accept");
                let h = Arc::clone(&hub_srv);
                let s = store_srv.clone();
                let c = cancel_srv.clone();
                tokio::spawn(async move {
                    handle_connection(stream, 1, s, h, c, StreamServerConfig::default()).await;
                });
            }
            cancel_srv.cancelled().await;
        });

        let (mut r_idle, _w_idle, ack) =
            connect_and_subscribe(&sock, json!({"type": "subscribe"})).await;
        assert_eq!(ack["type"], "subscribed");

        // Trigger indeterminate invalidation while NO dispatcher is running!
        hub.enqueue_indeterminate_invalidation();

        // Idle subscriber MUST wake up within 500 ms and receive `lagged` with null head!
        let lagged = tokio::time::timeout(Duration::from_millis(500), read_json_line(&mut r_idle))
            .await
            .expect("idle subscriber must wake up within 500 ms of indeterminate latch");
        assert_eq!(lagged["type"], "lagged");
        assert!(lagged["headBlockNumber"].is_null());

        // New subscriber MUST be rejected within 500 ms (before 2 s catch-up timeout)!
        let start = std::time::Instant::now();
        let (_r_new, _w_new, err_ack) =
            connect_and_subscribe(&sock, json!({"type": "subscribe"})).await;
        assert_eq!(err_ack["type"], "error");
        assert_eq!(err_ack["code"], "canonical_state_indeterminate");
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "indeterminate handshake must reject immediately before 2 s catch-up"
        );

        cancel.cancel();
        accept_task.await.expect("accept task join");
    }
}
