//! Whole-device backup (整机备份), the PC end.
//!
//! The phone's own backup app (`com.vivo.backuprestore`) does all the work and
//! treats the PC as a remote disk. Over a second WebSocket, `/backup/message` on
//! 10380 (same subprotocol and token as the control WS), it has the PC list,
//! create, rename and delete files under a backup directory, and it moves the
//! data itself as tar streams over HTTP (`/pc/data_backup`, `/pc/data_restore`).
//! The PC never looks inside a backup. The phone only offers this over USB.
//!
//! Wire format, from the official desktop 7.0.6 (`deviceBackup` module): text
//! frames `PREFIX:body`. The phone's commands arrive as
//! `DATA_BACKUP_FORWARD:{"requestId":R,"data":"{\"command\",\"requestId\":r,\"params\"}"}`
//! and are answered as
//! `DATA_BACKUP_FORWARD:{"requestId":R,"data":{"command","requestId":r,"data":"<reply JSON>"}}`,
//! the reply string cut into 32768-character fragments when longer.
//!
//! Writes are confined to the backup directory. Reads (listing, sizes) are not,
//! as in the official desktop: the phone browses the PC when the user picks
//! where backups go.
//!
//! Backup data: the phone announces a batch with `DATA_BACKUP:`, the PC fetches
//! it (`POST /pc/data_backup`), unpacks the tar into the backup directory and
//! reports each written file back (`SYNC_FILE_WRITE_STATE`).
//!
//! Not here yet: restore, renaming and deleting records. Their messages are
//! logged.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use pcsuite_net::ws::{WsClient, WsFrame};

use crate::config;
use crate::wsconn::{open_ws, Tls};

const FORWARD: &str = "DATA_BACKUP_FORWARD:";
const POWER_STATE: &str = "CHECK_POWER_STATE:";
const OPEN_PAGE: &str = "OPEN_BACKUP_TO_PC:";
const DATA_BACKUP: &str = "DATA_BACKUP:";
const DATA_RESTORE: &str = "DATA_RESTORE:";
/// Sic: the official spelling.
const BACKUP_APP_CLOSED: &str = "DATA_BACKUP_ClOSE:";
const RESTORE_SUCCESS: &str = "DATA_RESTORE_SUCCESS:";
const RESTORE_ERROR: &str = "DATA_RESTORE_ERROR:";

/// Replies longer than this many characters go out in fragments.
const FRAGMENT_CHARS: usize = 32768;
/// The phone re-asks; for the commands the official desktop caches, an answer
/// this fresh is sent again (with `cacheFlag:true`) instead of recomputed.
const CACHE_TTL: Duration = Duration::from_secs(10);
/// How long the phone gets to answer `CHECK_POWER_STATE` (official: 3 s, after
/// which it counts as "not in super power saving").
const POWER_STATE_WAIT: Duration = Duration::from_secs(3);

/// Where backups go.
pub struct BackupConfig {
    /// Control host and token of the session (`127.0.0.1` over USB).
    pub data_ip: String,
    pub token: String,
    /// The current backup directory; created when missing.
    pub root: PathBuf,
    /// Every backup directory used so far, the current one included.
    pub history: Vec<PathBuf>,
}

/// What [`BackupHandle::open_phone_page`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum OpenPage {
    /// The phone's 「备份至电脑」 page is open; the user carries on there.
    Opened,
    /// The phone is in super power saving, which blocks backup.
    PowerSave,
}

enum Cmd {
    OpenPage(oneshot::Sender<OpenPage>),
}

/// A live `/backup/message` channel. Dropping it closes the channel.
pub struct BackupHandle {
    cmds: mpsc::Sender<Cmd>,
    task: JoinHandle<()>,
}

impl Drop for BackupHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl BackupHandle {
    /// Open the phone's 「备份至电脑」 page, unless super power saving is on.
    pub async fn open_phone_page(&self) -> Result<OpenPage> {
        let (tx, rx) = oneshot::channel();
        self.cmds.send(Cmd::OpenPage(tx)).await.context("backup channel closed")?;
        rx.await.context("backup channel closed")
    }
}

/// Connect `/backup/message` and serve the phone's backup app on it. Events for
/// the app go to `events` as JSON objects with a `type`: `backupStatus` /
/// `restoreStatus` (the phone's progress, `data` as it sent it), `records` (its
/// record list), `pathChanged` (`path`: the phone moved the backup directory),
/// `appClosed` (the backup app went away), `ended` (the channel is gone).
pub async fn start(cfg: BackupConfig, events: mpsc::UnboundedSender<String>) -> Result<BackupHandle> {
    if let Err(e) = std::fs::create_dir_all(&cfg.root) {
        tracing::warn!(root = %cfg.root.display(), err = %e, "[backup] can't create the backup directory");
    }
    let subproto = format!("{},{}", config::SUBPROTOCOL_BASE, cfg.token);
    let ws = open_ws(&cfg.data_ip, 10380, "/backup/message", &subproto, &cfg.token, 3)
        .await
        .context("backup WS")?;
    tracing::info!(root = %cfg.root.display(), "[backup] /backup/message open");
    let (cmds, cmd_rx) = mpsc::channel(8);
    let (outbox, outbox_rx) = mpsc::unbounded_channel();
    let state = State {
        data_ip: cfg.data_ip,
        token: cfg.token,
        root: cfg.root,
        history: cfg.history,
        cache: HashMap::new(),
        power_wait: None,
        events,
        outbox,
    };
    let task = tokio::spawn(run(ws, cmd_rx, outbox_rx, state));
    Ok(BackupHandle { cmds, task })
}

struct State {
    data_ip: String,
    token: String,
    root: PathBuf,
    history: Vec<PathBuf>,
    cache: HashMap<String, (Instant, Value)>,
    /// An open-page request waiting for the phone's power-saving answer.
    power_wait: Option<(Instant, oneshot::Sender<OpenPage>)>,
    events: mpsc::UnboundedSender<String>,
    /// Messages for the phone from the transfer threads.
    outbox: mpsc::UnboundedSender<String>,
}

async fn run(
    mut ws: WsClient<Tls>,
    mut cmds: mpsc::Receiver<Cmd>,
    mut outbox: mpsc::UnboundedReceiver<String>,
    mut st: State,
) {
    let why: String = 'run: loop {
        let mut out = Vec::new();
        match timeout(Duration::from_millis(200), ws.recv()).await {
            Ok(Ok(WsFrame::Text(t))) => out = st.on_message(&t).await,
            Ok(Ok(WsFrame::Ping(p))) => {
                if let Err(e) = ws.send_pong(&p).await {
                    break format!("pong failed: {e}");
                }
            }
            Ok(Ok(WsFrame::Close)) => break "closed by the phone".into(),
            Ok(Ok(_)) => {}
            Ok(Err(e)) => break format!("read failed: {e}"),
            Err(_) => {}
        }
        while let Ok(cmd) = cmds.try_recv() {
            match cmd {
                Cmd::OpenPage(reply) => {
                    if st.power_wait.is_none() {
                        out.push(POWER_STATE.to_string());
                        st.power_wait = Some((Instant::now() + POWER_STATE_WAIT, reply));
                    }
                }
            }
        }
        if st.power_wait.as_ref().is_some_and(|(deadline, _)| Instant::now() >= *deadline) {
            out.extend(st.power_answer(false));
        }
        while let Ok(msg) = outbox.try_recv() {
            out.push(msg);
        }
        for msg in out {
            if let Err(e) = ws.send_text(&msg).await {
                break 'run format!("send failed: {e}");
            }
        }
    };
    tracing::info!(why, "[backup] /backup/message ended");
    let _ = st.events.send(json!({"type": "ended"}).to_string());
}

impl State {
    /// Handle one message from the phone; returns what to send back.
    async fn on_message(&mut self, t: &str) -> Vec<String> {
        let Some(colon) = t.find(':') else { return Vec::new() };
        let (prefix, body) = t.split_at(colon + 1);
        match prefix {
            FORWARD => self.on_forward(body).await,
            POWER_STATE => {
                let on = serde_json::from_str::<Value>(body)
                    .ok()
                    .is_some_and(|v| v["result"] == "on");
                tracing::info!(on, "[backup] phone super power saving");
                self.power_answer(on)
            }
            BACKUP_APP_CLOSED => {
                tracing::info!("[backup] the phone's backup app closed");
                self.event(json!({"type": "appClosed"}));
                Vec::new()
            }
            DATA_BACKUP => {
                self.on_data_backup(body);
                Vec::new()
            }
            DATA_RESTORE | RESTORE_SUCCESS | RESTORE_ERROR => {
                tracing::warn!(
                    msg = %t.chars().take(300).collect::<String>(),
                    "[backup] data transfer requested — not implemented yet"
                );
                Vec::new()
            }
            _ => {
                tracing::info!(msg = %t.chars().take(300).collect::<String>(), "[backup] unhandled message");
                Vec::new()
            }
        }
    }

    /// Settle a pending open-page request: open the page unless power saving is on.
    fn power_answer(&mut self, power_save: bool) -> Vec<String> {
        let Some((_, reply)) = self.power_wait.take() else { return Vec::new() };
        if power_save {
            let _ = reply.send(OpenPage::PowerSave);
            Vec::new()
        } else {
            let _ = reply.send(OpenPage::Opened);
            tracing::info!("[backup] asked the phone to open 「备份至电脑」");
            vec![OPEN_PAGE.to_string()]
        }
    }

    fn event(&self, v: Value) {
        let _ = self.events.send(v.to_string());
    }

    /// `DATA_BACKUP:{"requestId","data":<file info>}`: the phone has a batch
    /// ready; fetch it on a thread of its own (official `BackupRequest`).
    fn on_data_backup(&self, body: &str) {
        let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let (Some(request_id), Some(file_info)) = (v["requestId"].as_str(), v["data"].as_str()) else {
            tracing::warn!(body = %body.chars().take(300).collect::<String>(), "[backup] DATA_BACKUP without requestId/data");
            return;
        };
        let (host, token, root) = (self.data_ip.clone(), self.token.clone(), self.root.clone());
        let (request_id, file_info) = (request_id.to_string(), file_info.to_string());
        let (outbox, events) = (self.outbox.clone(), self.events.clone());
        tokio::task::spawn_blocking(move || {
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::{Arc, Mutex};
            tracing::info!(%request_id, %file_info, "[backup] pulling backup data");
            let started = Instant::now();
            let report = Arc::new(Mutex::new(WriteReport::new(outbox)));
            // Results go out on a clock, not as files land (official: a 3 s
            // setInterval). The phone holds back the end of a batch until it hears
            // about the files before it; a report that only fires on the next
            // finished file never comes, and both sides wait out the timeout.
            let stop = Arc::new(AtomicBool::new(false));
            let ticker = {
                let (report, stop) = (report.clone(), stop.clone());
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(200));
                        let mut r = report.lock().unwrap();
                        if r.last.elapsed() >= REPORT_EVERY {
                            r.flush();
                        }
                    }
                })
            };
            let r = pull_backup(&host, &token, &request_id, &file_info, &root, &mut |rel, err| {
                report.lock().unwrap().file(rel, err)
            });
            stop.store(true, Ordering::Relaxed);
            let _ = ticker.join();
            let mut report = report.lock().unwrap();
            report.flush();
            match &r {
                Ok(bytes) => tracing::info!(
                    %request_id, bytes, files = report.total, secs = started.elapsed().as_secs(),
                    "[backup] backup data received"
                ),
                Err(e) => tracing::warn!(%request_id, err = %format!("{e:#}"), files = report.total, "[backup] backup data pull failed"),
            }
            let _ = events.send(
                json!({"type": "transfer", "ok": r.is_ok(), "bytes": r.as_ref().ok(), "files": report.total})
                    .to_string(),
            );
        });
    }

    async fn on_forward(&mut self, body: &str) -> Vec<String> {
        let Ok(outer) = serde_json::from_str::<Value>(body) else {
            tracing::warn!(len = body.len(), "[backup] forward message isn't JSON");
            return Vec::new();
        };
        let Some(inner) = outer["data"].as_str().and_then(|d| serde_json::from_str::<Value>(d).ok()) else {
            tracing::warn!("[backup] forward message without a command");
            return Vec::new();
        };
        let Some(command) = inner["command"].as_str().map(str::to_string) else { return Vec::new() };
        if let Some(err) = outer.get("error").filter(|e| !e.is_null()) {
            tracing::info!(%command, %err, "[backup] the phone reported an error");
            return Vec::new();
        }
        let params = inner.get("params").cloned().unwrap_or(Value::Null);
        tracing::info!(
            %command,
            params = %params.to_string().chars().take(300).collect::<String>(),
            "[backup] phone command"
        );
        let key = format!("{command}{params}");
        if let Some((at, cached)) = self.cache.get(&key) {
            if at.elapsed() <= CACHE_TTL {
                let mut v = cached.clone();
                v["cacheFlag"] = json!(true);
                return reply(&outer["requestId"], &command, &inner["requestId"], &v);
            }
        }
        let (root, history) = (self.root.clone(), self.history.clone());
        let cmd = command.clone();
        let outcome = tokio::task::spawn_blocking(move || execute(&cmd, &params, &root, &history))
            .await
            .unwrap_or(Outcome::Nothing);
        match outcome {
            Outcome::Reply(v) => reply(&outer["requestId"], &command, &inner["requestId"], &v),
            Outcome::CachedReply(v) => {
                self.cache.retain(|_, (at, _)| at.elapsed() <= CACHE_TTL);
                self.cache.insert(key, (Instant::now(), v.clone()));
                reply(&outer["requestId"], &command, &inner["requestId"], &v)
            }
            Outcome::Event(v) => {
                self.event(v);
                Vec::new()
            }
            Outcome::NewRoot(path) => {
                tracing::info!(path = %path.display(), "[backup] the phone moved the backup directory");
                if !self.history.contains(&path) {
                    self.history.push(path.clone());
                }
                self.root = path.clone();
                self.event(json!({"type": "pathChanged", "path": path.to_string_lossy()}));
                Vec::new()
            }
            Outcome::Nothing => Vec::new(),
        }
    }
}

/// A PC-initiated `DATA_BACKUP_FORWARD:` message (official `notifyWs`): unlike a
/// reply, `data` is an object here and carries `params`.
fn notify_msg(command: &str, params: Value) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    let msg = json!({"requestId": id, "data": {"command": command, "requestId": id, "params": params}});
    format!("{FORWARD}{msg}")
}

/// How long the backup data stream may stay silent before the pull gives up
/// (the official desktop's request timeout).
const PULL_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const PULL_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// Written-file results go back to the phone this often, and at once after a
/// file named like `status_temp_temp` (the backup app's stage marker, it seems).
const REPORT_EVERY: Duration = Duration::from_secs(3);

/// The per-file results the phone waits for (`SYNC_FILE_WRITE_STATE`).
struct WriteReport {
    outbox: mpsc::UnboundedSender<String>,
    pending: Vec<Value>,
    last: Instant,
    total: usize,
}

impl WriteReport {
    fn new(outbox: mpsc::UnboundedSender<String>) -> Self {
        WriteReport { outbox, pending: Vec::new(), last: Instant::now(), total: 0 }
    }

    /// `rel`: the path under the backup directory, as the official desktop reports it.
    fn file(&mut self, rel: &Path, err: Option<String>) {
        let file_path = phone_path(rel);
        let marker = file_path.contains("status_temp_temp");
        let mut v = json!({"filePath": file_path, "isSuccess": err.is_none()});
        if let Some(e) = err {
            v["errorMsg"] = json!(e);
        }
        self.pending.push(v);
        self.total += 1;
        if marker {
            self.flush();
        }
    }

    fn flush(&mut self) {
        self.last = Instant::now();
        if self.pending.is_empty() {
            return;
        }
        let result = std::mem::take(&mut self.pending);
        let _ = self.outbox.send(notify_msg("SYNC_FILE_WRITE_STATE", json!({"result": result})));
    }
}

/// `encodeURIComponent`.
fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Fetch one batch of backup data: `POST /pc/data_backup` answers with a tar
/// stream, written into the backup directory as it arrives. `on_file` hears
/// about each file written (path under `root`, error). Returns the bytes
/// received. Blocking.
fn pull_backup(
    host: &str,
    token: &str,
    request_id: &str,
    file_info: &str,
    root: &Path,
    on_file: &mut dyn FnMut(&Path, Option<String>),
) -> Result<u64> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    let port = crate::mdfs::CONTROL_PORT;
    let addr = (host, port).to_socket_addrs()?.next().with_context(|| format!("resolve {host}:{port}"))?;
    let mut s = TcpStream::connect_timeout(&addr, PULL_CONNECT_TIMEOUT).with_context(|| format!("connect {host}:{port}"))?;
    s.set_nodelay(true).ok();
    s.set_read_timeout(Some(PULL_IDLE_TIMEOUT)).ok();
    let head = format!(
        "POST /pc/data_backup?requestId={}&file_info={} HTTP/1.1\r\nHost: {host}:{port}\r\n\
         X-ES-HTTP-VERSION: 1\r\nnewToken: {token}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        url_encode(request_id),
        url_encode(file_info),
    );
    s.write_all(head.as_bytes())?;
    s.flush()?;

    let mut r = BufReader::with_capacity(256 * 1024, s);
    let mut status_line = String::new();
    r.read_line(&mut status_line).context("backup data reply")?;
    let status = status_line.split_whitespace().nth(1).and_then(|c| c.parse::<u16>().ok()).unwrap_or(0);
    let (mut chunked, mut length) = (false, None::<u64>);
    loop {
        let mut line = String::new();
        if r.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
            chunked = true;
        } else if let Some(v) = lower.strip_prefix("content-length:") {
            length = v.trim().parse().ok();
        }
    }
    if status != 200 {
        let mut body = Vec::new();
        let _ = r.take(512).read_to_end(&mut body);
        anyhow::bail!("/pc/data_backup -> HTTP {status}: {}", String::from_utf8_lossy(&body).trim());
    }
    let body: Box<dyn Read> = if chunked {
        Box::new(crate::mdfs::ChunkedReader::new(r))
    } else if let Some(n) = length {
        Box::new(r.take(n))
    } else {
        Box::new(r)
    };
    let mut counted = CountingReader { inner: body, bytes: 0 };
    extract_backup_tar(&mut counted, root, on_file)?;
    Ok(counted.bytes)
}

struct CountingReader<R> {
    inner: R,
    bytes: u64,
}

impl<R: std::io::Read> std::io::Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes += n as u64;
        Ok(n)
    }
}

/// Unpack the phone's backup tar into `root`. Entries name absolute PC paths
/// (the ones the phone learned from us), Windows-style; relative names are
/// taken as under `root`. One that would land outside `root` aborts the pull,
/// as in the official desktop. Links and special files are skipped. Uses the
/// mdfs tar reader: the phone's directory headers carry a size with no data.
fn extract_backup_tar(
    src: &mut impl std::io::Read,
    root: &Path,
    on_file: &mut dyn FnMut(&Path, Option<String>),
) -> Result<()> {
    use crate::mdfs::{pax_path, read_block, skip, tar_size, ustar_name};
    use std::io::Read;
    let mut long_name: Option<String> = None;
    let mut hdr = [0u8; 512];
    loop {
        if !read_block(src, &mut hdr).context("read tar header")? || hdr.iter().all(|&b| b == 0) {
            return Ok(());
        }
        let size = tar_size(&hdr[124..136]);
        let padded = size.div_ceil(512) * 512;
        let typeflag = hdr[156];
        match typeflag {
            b'L' | b'x' => {
                let mut meta = Vec::with_capacity(size as usize);
                (&mut *src).take(size).read_to_end(&mut meta).context("read tar extension")?;
                skip(src, padded - size)?;
                long_name = if typeflag == b'L' {
                    let nul = meta.iter().position(|&b| b == 0).unwrap_or(meta.len());
                    Some(String::from_utf8_lossy(&meta[..nul]).into_owned())
                } else {
                    pax_path(&meta).or(long_name)
                };
                continue;
            }
            b'5' | b'0' | 0 | b'7' => {}
            _ => {
                // Links, global pax headers, … — nothing to write.
                skip(src, padded)?;
                long_name = None;
                continue;
            }
        }
        let name = long_name.take().unwrap_or_else(|| ustar_name(&hdr));
        let local = local_path(&name);
        let dest = if local.is_absolute() { local } else { root.join(local) };
        if !inside(root, &dest) {
            anyhow::bail!("tar entry outside the backup directory: {name}");
        }
        let rel = dest.strip_prefix(root).unwrap_or(&dest).to_path_buf();
        if typeflag == b'5' {
            // No data follows a directory header, whatever its size says.
            std::fs::create_dir_all(&dest).with_context(|| format!("create {}", dest.display()))?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let written = std::fs::File::create(&dest).and_then(|mut f| std::io::copy(&mut (&mut *src).take(size), &mut f));
        match written {
            Ok(n) if n == size => {
                skip(src, padded - size)?;
                on_file(&rel, None);
            }
            Ok(n) => anyhow::bail!("tar stream ended inside {name} ({n} of {size} bytes)"),
            Err(e) => {
                // Can't tell how much of the entry was consumed: the stream is lost.
                on_file(&rel, Some(e.to_string()));
                return Err(e).with_context(|| format!("write {}", dest.display()));
            }
        }
    }
}

/// What one phone command comes to.
enum Outcome {
    Reply(Value),
    /// A reply the official desktop caches for [`CACHE_TTL`].
    CachedReply(Value),
    Event(Value),
    NewRoot(PathBuf),
    Nothing,
}

/// The `DATA_BACKUP_FORWARD:` frames answering one command.
fn reply(outer_id: &Value, command: &str, inner_id: &Value, data: &Value) -> Vec<String> {
    let text = data.to_string();
    let parts = split_chars(&text, FRAGMENT_CHARS);
    let count = parts.len();
    parts
        .into_iter()
        .enumerate()
        .map(|(i, part)| {
            let mut d = json!({"command": command, "requestId": inner_id, "data": part});
            if count > 1 {
                d["fragmentCount"] = json!(count);
                d["fragmentIndex"] = json!(i);
            }
            format!("{FORWARD}{}", json!({"requestId": outer_id, "data": d}))
        })
        .collect()
}

fn split_chars(s: &str, n: usize) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    chars.chunks(n).map(|c| c.iter().collect()).collect()
}

/// Run one phone command against the disk. Blocking.
fn execute(command: &str, params: &Value, root: &Path, history: &[PathBuf]) -> Outcome {
    let path_param = |k: &str| params[k].as_str().map(local_path);
    match command {
        "BACKUP_STATUS_SYNC" => Outcome::Event(json!({"type": "backupStatus", "data": params})),
        "RESTORE_STATUS_SYNC" => Outcome::Event(json!({"type": "restoreStatus", "data": params})),
        // Sic: the official command name.
        "NOTITY_BACKUP_RECORD_LIST" => Outcome::Event(json!({"type": "records", "data": params["recordList"]})),
        "NOTIFY_BACKUP_PATH_MODIFY" => match path_param("newPath") {
            Some(p) if acceptable_root(&p) => Outcome::NewRoot(p),
            other => {
                tracing::warn!(path = ?other, "[backup] refused to move the backup directory there");
                Outcome::Nothing
            }
        },
        "GET_CURRENT_STORAGE_TARGET" => {
            let root_s = root.to_string_lossy();
            Outcome::Reply(match disk_info(root) {
                Some(d) => json!({
                    "rootPath": root_s, "isUsing": false, "isBroken": !root.exists(),
                    "totalSize": d.total, "availableSize": d.available, "usedSize": d.used,
                }),
                None => json!({
                    "rootPath": root_s, "isUsing": false, "isBroken": true,
                    "totalSize": 0, "availableSize": 0, "usedSize": 0,
                }),
            })
        }
        "GET_HISTORY_FILE_PATH_LIST" => {
            // Official `getPathHistory`: the history, or the current directory
            // alone when there is none yet.
            let list: Vec<Value> = if history.is_empty() { vec![root] } else { history.iter().map(PathBuf::as_path).collect() }
                .into_iter()
                .map(|p| json!({"path": p.to_string_lossy(), "isBroken": !p.exists(), "isCurrent": p == root}))
                .collect();
            Outcome::Reply(json!({"historyPaths": list}))
        }
        "GET_LIST_FILES" => {
            // The official desktop ignores the command without both.
            let (Some(dir), Some(depth)) = (path_param("path"), params["depth"].as_u64().filter(|d| *d > 0)) else {
                tracing::warn!("[backup] GET_LIST_FILES without path and depth");
                return Outcome::Nothing;
            };
            let dir_s = dir.to_string_lossy().to_string();
            let infos: Vec<Value> = list_files(&dir, depth)
                .into_iter()
                .map(|f| {
                    let full = f.path.to_string_lossy();
                    json!({
                        "fileName": full.replacen(&dir_s, "", 1),
                        "fileSize": f.size, "lasModifyTime": f.mtime_ms, "isDirectory": f.is_dir,
                    })
                })
                .collect();
            Outcome::Reply(json!({"rootPath": dir_s, "fileInfos": infos}))
        }
        "GET_SPECIFIED_PATH_SIZE" => {
            let Some(p) = path_param("path") else { return Outcome::Nothing };
            let (size, is_dir, err) = path_size(&p);
            Outcome::CachedReply(json!({
                "isSuccess": err.is_none(), "isDirectory": is_dir, "size": size,
                "errorMsg": err.unwrap_or_default(),
            }))
        }
        "CHECK_PATH_EXISTS" => {
            let exists = path_param("path").is_some_and(|p| p.exists());
            Outcome::CachedReply(json!({"existFlag": exists}))
        }
        "REQUEST_DIRECTORY_PERMISSION" => {
            let Some(p) = path_param("path") else { return Outcome::Nothing };
            Outcome::CachedReply(json!({"permission": dir_permission(root, &p)}))
        }
        "MAKE_DIRECTORY" => Outcome::Reply(write_op(root, path_param("path"), |p| std::fs::create_dir_all(p), true)),
        "CREATE_FILE" => {
            let p = path_param("path").or_else(|| path_param("filePath"));
            Outcome::Reply(write_op(root, p, |p| std::fs::File::create(p).map(drop), false))
        }
        "DELETE_FILE" => Outcome::Reply(write_op(root, path_param("path"), remove_all, false)),
        "RENAME_FILE" => {
            let (from, to) = (path_param("originPath"), path_param("newPath"));
            let err = match (&from, &to) {
                (Some(f), _) if !inside(root, f) => "unvalid originPath, only can oper sub path from backupPath".to_string(),
                (_, Some(t)) if !inside(root, t) => "unvalid newPath, only can oper sub path from backupPath".to_string(),
                (Some(f), Some(t)) => std::fs::rename(f, t).err().map(|e| e.to_string()).unwrap_or_default(),
                _ => "missing path".to_string(),
            };
            Outcome::Reply(json!({"isSuccess": err.is_empty(), "errorMsg": err}))
        }
        "REQUEST_BACKUP_RECORD" => {
            let dir = path_param("path").unwrap_or_else(|| root.to_path_buf());
            let records: Vec<Value> = read_records(&dir)
                .into_iter()
                .map(|r| json!({"meteData": r.meta, "path": phone_path(&r.dir)}))
                .collect();
            Outcome::Reply(json!({"records": records}))
        }
        "RENAME_BACKUP_RECORD" | "NOTIFY_DELETE_BACKUP_RECORD" | "REQUEST_FILE_READ_STREAM_FLUSH" => {
            tracing::warn!(command, "[backup] not implemented yet");
            Outcome::Nothing
        }
        _ => {
            tracing::warn!(command, "[backup] unknown command");
            Outcome::Nothing
        }
    }
}

/// Run a write that must stay inside the backup directory (`or_root`: the
/// directory itself is fine too). The reply shape is the official one.
fn write_op(
    root: &Path,
    target: Option<PathBuf>,
    op: impl FnOnce(&Path) -> std::io::Result<()>,
    or_root: bool,
) -> Value {
    let Some(target) = target else {
        return json!({"isSuccess": false, "errorMsg": "missing path"});
    };
    let allowed = if or_root { inside_or_root(root, &target) } else { inside(root, &target) };
    if !allowed {
        tracing::warn!(target = %target.display(), "[backup] refused a write outside the backup directory");
        return json!({"isSuccess": false, "errorMsg": "unvalid path, only can oper sub path from backupPath"});
    }
    match op(&target) {
        Ok(()) => json!({"isSuccess": true}),
        Err(e) => json!({"isSuccess": false, "errorMsg": e.to_string()}),
    }
}

fn remove_all(p: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(p)?.is_dir() {
        std::fs::remove_dir_all(p)
    } else {
        std::fs::remove_file(p)
    }
}

/// A phone path in this machine's form. The phone writes `\` separators
/// (the protocol was made for Windows), and sometimes `/`.
fn local_path(p: &str) -> PathBuf {
    if p.contains('\\') {
        PathBuf::from(p.split('\\').collect::<Vec<_>>().join("/"))
    } else {
        PathBuf::from(p)
    }
}

/// A path for the phone, with `\` separators (official `formatPath2WsMsgPath`).
fn phone_path(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\")
}

/// Whether `target` lies strictly inside `root`. Purely lexical, so any `..`
/// in `target` disqualifies it outright — it could climb back out.
fn inside(root: &Path, target: &Path) -> bool {
    inside_or_root(root, target) && target.components().count() > root.components().count()
}

fn inside_or_root(root: &Path, target: &Path) -> bool {
    target.is_absolute()
        && !target.components().any(|c| matches!(c, Component::ParentDir))
        && target.starts_with(root)
}

/// A directory the phone may move backups to: one that exists, under the
/// user's home. Writes follow the backup directory, so it can't be `/`.
fn acceptable_root(p: &Path) -> bool {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    p.is_dir() && home.is_some_and(|h| inside(&h, p))
}

struct DiskInfo {
    total: u64,
    available: u64,
    used: u64,
}

/// Space on the volume holding `path`, in bytes, from `df -kP`.
fn disk_info(path: &Path) -> Option<DiskInfo> {
    let out = std::process::Command::new("/bin/df").arg("-kP").arg(path).output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_df(&String::from_utf8_lossy(&out.stdout))
}

/// `Filesystem 1024-blocks Used Available Capacity Mounted on`, then one line.
/// The numbers are the three fields before the `NN%` capacity: the filesystem
/// name and mount point may both contain spaces.
fn parse_df(text: &str) -> Option<DiskInfo> {
    let fields: Vec<&str> = text.lines().nth(1)?.split_whitespace().collect();
    let cap = fields.iter().position(|f| f.ends_with('%'))?;
    let kib = |i: usize| -> Option<u64> { Some(fields.get(i)?.parse::<u64>().ok()? * 1024) };
    Some(DiskInfo {
        total: kib(cap.checked_sub(3)?)?,
        used: kib(cap - 2)?,
        available: kib(cap - 1)?,
    })
}

/// Official `checkDirPermission`: read = list it, write = create and remove a
/// `test.txt` in it. 1 read+write, 2 read only, 3 write only, 4 neither. The
/// write test only runs inside the backup directory; elsewhere it fails.
fn dir_permission(root: &Path, dir: &Path) -> u8 {
    let read = std::fs::read_dir(dir).is_ok();
    let write = inside_or_root(root, dir) && {
        let probe = dir.join("test.txt");
        std::fs::write(&probe, "test").is_ok() && probe.exists() && std::fs::remove_file(&probe).is_ok()
    };
    match (read, write) {
        (true, true) => 1,
        (true, false) => 2,
        (false, true) => 3,
        (false, false) => 4,
    }
}

struct FileInfo {
    path: PathBuf,
    size: u64,
    mtime_ms: u64,
    is_dir: bool,
}

/// Official `getFolderFileInfo`: `dir` itself, then what is under it, entering
/// directories down to `depth` levels (`dir` is level 1). Unreadable entries
/// are skipped.
fn list_files(dir: &Path, depth: u64) -> Vec<FileInfo> {
    fn walk(p: &Path, level: u64, depth: u64, out: &mut Vec<FileInfo>) {
        let Ok(m) = std::fs::metadata(p) else { return };
        out.push(FileInfo {
            path: p.to_path_buf(),
            size: m.len(),
            mtime_ms: mtime_ms(&m),
            is_dir: m.is_dir(),
        });
        if m.is_dir() && level <= depth {
            if let Ok(rd) = std::fs::read_dir(p) {
                for e in rd.flatten() {
                    walk(&e.path(), level + 1, depth, out);
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, 1, depth, &mut out);
    out
}

fn mtime_ms(m: &std::fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64)
}

/// Official `getFolderSize`: total bytes of the files under `p` (or of `p`),
/// whether it is a directory, and the first error.
fn path_size(p: &Path) -> (u64, bool, Option<String>) {
    fn sum(p: &Path) -> std::io::Result<u64> {
        let m = std::fs::metadata(p)?;
        if m.is_file() {
            return Ok(m.len());
        }
        let mut total = 0;
        for e in std::fs::read_dir(p)? {
            total += sum(&e?.path())?;
        }
        Ok(total)
    }
    let is_dir = std::fs::metadata(p).map(|m| m.is_dir()).unwrap_or(true);
    match sum(p) {
        Ok(n) => (n, is_dir, None),
        Err(e) => (0, is_dir, Some(e.to_string())),
    }
}

/// The official checksum in record directory names and `metadata.d6`:
/// base64(sha256), `/` turned into `_`, `=` and `+` dropped.
fn record_hash(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .encode(pcsuite_crypto::sha256(data))
        .replace('/', "_")
        .replace(['=', '+'], "")
}

struct Record {
    dir: PathBuf,
    meta: Value,
    time: i64,
}

/// The valid backup records under `<root>/vivo/vivoBackup`, newest first
/// (official `readPcBackupRecords`). A record is a directory named `A-B-C`
/// holding `metadata` (JSON) and `manifest`; it counts only when its name
/// contains the first 32 characters of the metadata checksum and `metadata.d6`
/// matches the manifest's. `result_info`, when present, corrects size, time
/// and failure count.
fn read_records(root: &Path) -> Vec<Record> {
    let base = root.join("vivo").join("vivoBackup");
    let Ok(rd) = std::fs::read_dir(&base) else { return Vec::new() };
    let mut out: Vec<Record> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter_map(|dir| read_record(&dir))
        .collect();
    out.sort_by(|a, b| b.time.cmp(&a.time));
    out
}

fn read_record(dir: &Path) -> Option<Record> {
    let meta_text = std::fs::read_to_string(dir.join("metadata")).ok()?;
    let manifest = std::fs::read(dir.join("manifest")).ok()?;
    let mut meta: Value = serde_json::from_str(&meta_text).ok()?;
    if meta_text.is_empty() || manifest.is_empty() {
        return None;
    }
    let name = dir.file_name()?.to_string_lossy().to_string();
    let check: String = record_hash(meta_text.as_bytes()).chars().take(32).collect();
    if !name.contains(&check) {
        tracing::warn!(dir = %dir.display(), "[backup] record metadata check failed");
        return None;
    }
    if meta["d6"].as_str() != Some(record_hash(&manifest).as_str()) {
        tracing::warn!(dir = %dir.display(), "[backup] record manifest check failed");
        return None;
    }
    if let Some(info) = std::fs::read_to_string(dir.join("result_info"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    {
        let exceptions = info["exceptionCount"].as_i64().unwrap_or(0);
        if exceptions > 0 {
            meta["cn"] = json!(path_size(dir).0);
        }
        if let Some(ts) = info["timestamps"].as_i64().filter(|t| *t > 0) {
            meta["a2"] = json!(ts);
        }
        meta["kn"] = json!(exceptions);
    }
    let time = meta["a2"].as_i64().unwrap_or(0);
    Some(Record { dir: dir.to_path_buf(), meta, time })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_confinement() {
        assert_eq!(local_path(r"\Users\me\B\vivo"), PathBuf::from("/Users/me/B/vivo"));
        assert_eq!(local_path("/Users/me/B"), PathBuf::from("/Users/me/B"));
        assert_eq!(phone_path(Path::new("/Users/me/B/x")), r"\Users\me\B\x");
        let root = Path::new("/Users/me/B");
        assert!(inside(root, Path::new("/Users/me/B/vivo/x")));
        assert!(!inside(root, root));
        assert!(inside_or_root(root, root));
        assert!(!inside(root, Path::new("/Users/me/Bx/y")), "component-wise, not a string prefix");
        assert!(!inside(root, Path::new("/Users/me/B/../evil")), "no climbing out");
        assert!(!inside(root, Path::new("B/x")), "relative paths never count");
    }

    #[test]
    fn df_with_spaces() {
        let out = "Filesystem     1024-blocks      Used Available Capacity  Mounted on\n\
                   /dev/disk3s1s1   971350180  11293108 527614800     3%    /Volumes/My Disk\n";
        let d = parse_df(out).unwrap();
        assert_eq!(d.total, 971350180 * 1024);
        assert_eq!(d.used, 11293108 * 1024);
        assert_eq!(d.available, 527614800 * 1024);
        assert!(parse_df("garbage").is_none());
    }

    #[test]
    fn replies_fragment() {
        let one = reply(&json!("R"), "CHECK_PATH_EXISTS", &json!("r"), &json!({"existFlag": true}));
        assert_eq!(one.len(), 1);
        let v: Value = serde_json::from_str(one[0].strip_prefix(FORWARD).unwrap()).unwrap();
        assert_eq!(v["requestId"], "R");
        assert_eq!(v["data"]["requestId"], "r");
        assert_eq!(v["data"]["data"], r#"{"existFlag":true}"#, "the reply object travels as a string");
        assert!(v["data"].get("fragmentCount").is_none());

        let big = json!({"x": "啊".repeat(FRAGMENT_CHARS)});
        let parts = reply(&json!("R"), "GET_LIST_FILES", &json!("r"), &big);
        assert_eq!(parts.len(), 2);
        let joined: String = parts
            .iter()
            .map(|p| {
                let v: Value = serde_json::from_str(p.strip_prefix(FORWARD).unwrap()).unwrap();
                assert_eq!(v["data"]["fragmentCount"], 2);
                v["data"]["data"].as_str().unwrap().to_string()
            })
            .collect();
        assert_eq!(joined, big.to_string());
    }

    /// A GNU longname entry carrying `name`, then the entry itself.
    fn tar_entry(name: &str, typeflag: u8, data: &[u8]) -> Vec<u8> {
        fn header(name: &[u8], typeflag: u8, size: usize) -> Vec<u8> {
            let mut h = vec![0u8; 512];
            h[..name.len().min(100)].copy_from_slice(&name[..name.len().min(100)]);
            h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
            h[156] = typeflag;
            h
        }
        let pad = |v: &mut Vec<u8>| v.resize(v.len().div_ceil(512) * 512, 0);
        let mut out = header(b"././@LongLink", b'L', name.len() + 1);
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        pad(&mut out);
        // The phone's quirk: a directory header with a size and no data.
        out.extend(header(b"short", typeflag, if typeflag == b'5' { 3452 } else { data.len() }));
        if typeflag != b'5' {
            out.extend_from_slice(data);
            pad(&mut out);
        }
        out
    }

    #[test]
    fn backup_tar_lands_inside_and_is_reported() {
        let root = std::env::temp_dir().join(format!("pcsuite-backup-tar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let win = |rel: &str| phone_path(&root.join(rel));
        let mut tar = tar_entry(&win("vivo/vivoBackup/rec/settings"), b'5', b"");
        tar.extend(tar_entry(&win("vivo/vivoBackup/rec/settings/a.bin"), b'0', b"hello"));
        tar.extend(tar_entry("vivo/vivoBackup/rec/status_temp_temp", b'0', b"x"));
        tar.extend(vec![0u8; 1024]);

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut report = WriteReport::new(tx);
        extract_backup_tar(&mut tar.as_slice(), &root, &mut |rel, err| report.file(rel, err)).unwrap();
        assert_eq!(std::fs::read(root.join("vivo/vivoBackup/rec/settings/a.bin")).unwrap(), b"hello");
        assert!(root.join("vivo/vivoBackup/rec/status_temp_temp").exists());
        assert_eq!(report.total, 2, "files are reported, directories are not");
        // The stage marker flushed both results at once.
        let msg = rx.try_recv().unwrap();
        let v: Value = serde_json::from_str(msg.strip_prefix(FORWARD).unwrap()).unwrap();
        assert_eq!(v["data"]["command"], "SYNC_FILE_WRITE_STATE");
        let result = &v["data"]["params"]["result"];
        assert_eq!(result[0]["filePath"], r"vivo\vivoBackup\rec\settings\a.bin");
        assert_eq!(result[0]["isSuccess"], true);
        assert_eq!(result[1]["filePath"], r"vivo\vivoBackup\rec\status_temp_temp");

        // An entry pointing outside the backup directory stops the pull.
        let evil = tar_entry(&phone_path(&root.parent().unwrap().join("evil.txt")), b'0', b"no");
        assert!(extract_backup_tar(&mut evil.as_slice(), &root, &mut |_, _| {}).is_err());
        assert!(!root.parent().unwrap().join("evil.txt").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn url_encoding_matches_encode_uri_component() {
        assert_eq!(url_encode("cf2fd35e-60d4_x.y"), "cf2fd35e-60d4_x.y");
        assert_eq!(url_encode("a b/c\\d"), "a%20b%2Fc%5Cd");
        assert_eq!(url_encode("备"), "%E5%A4%87");
    }

    #[test]
    fn records_validate_their_checksums() {
        let root = std::env::temp_dir().join(format!("pcsuite-backup-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let manifest = b"\x00\x01manifest";
        let meta = format!(r#"{{"a1":"id1","a2":1000,"b2":"name","cn":5,"d6":"{}"}}"#, record_hash(manifest));
        let good = root.join("vivo/vivoBackup").join(format!("a-b-{}", &record_hash(meta.as_bytes())[..32]));
        std::fs::create_dir_all(&good).unwrap();
        std::fs::write(good.join("metadata"), &meta).unwrap();
        std::fs::write(good.join("manifest"), manifest).unwrap();
        std::fs::write(good.join("result_info"), r#"{"exceptionCount":0,"timestamps":2000}"#).unwrap();
        let bad = root.join("vivo/vivoBackup/a-b-wronghash");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("metadata"), &meta).unwrap();
        std::fs::write(bad.join("manifest"), manifest).unwrap();

        let recs = read_records(&root);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].meta["a1"], "id1");
        assert_eq!(recs[0].meta["a2"], 2000, "result_info's timestamp wins");
        assert_eq!(recs[0].meta["kn"], 0);

        // Writes stay inside; reads are answered.
        let made = write_op(&root, Some(root.join("vivo/new")), |p| std::fs::create_dir_all(p), true);
        assert_eq!(made["isSuccess"], true);
        let outside = write_op(&root, Some(root.parent().unwrap().join("x")), |p| std::fs::create_dir_all(p), true);
        assert_eq!(outside["isSuccess"], false);
        assert_eq!(dir_permission(&root, &root), 1);
        assert_eq!(dir_permission(&root, Path::new("/")), 2, "no write test outside");
        let listed = list_files(&root, 1);
        assert_eq!(listed[0].path, root, "the directory itself comes first");
        assert!(listed.iter().any(|f| f.path == root.join("vivo")));
        assert!(!listed.iter().any(|f| f.path == root.join("vivo/vivoBackup")), "depth 1 stops one level down");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
