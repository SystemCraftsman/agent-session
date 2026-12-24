//! Codex servers that keep sessions running without a window.
//!
//! `codex` normally ends with its terminal. With `--remote` it only shows a
//! session that a separate `codex app-server` runs. Profiles can use different
//! accounts and keys, so each one gets a server of its own, listening on
//! `<codex home>/agent-session/<profile>.sock`. The server also tells what its
//! sessions are doing. Its protocol is experimental: whatever does not answer
//! as expected counts as not running, and chats fall back to plain `codex`.
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::live::{LiveSession, LiveStatus};

/// Name of the server for sessions without a profile. Not a valid profile.
const NO_PROFILE: &str = "+default";
const ANSWER_WITHIN: Duration = Duration::from_millis(1500);
const START_WITHIN: Duration = Duration::from_secs(10);
/// Long sessions take a while to load.
const RESUME_WITHIN: Duration = Duration::from_secs(15);
const POLL_EVERY: Duration = Duration::from_secs(1);
/// Larger messages are not something we asked for.
const MAX_MESSAGE: u64 = 64 * 1024 * 1024;

fn servers_dir(codex_home: &Path) -> PathBuf {
    codex_home.join("agent-session")
}

pub fn socket_path(codex_home: &Path, profile: Option<&str>) -> PathBuf {
    servers_dir(codex_home).join(format!("{}.sock", profile.unwrap_or(NO_PROFILE)))
}

/// Profile of the server behind a socket.
pub fn socket_profile(socket: &Path) -> Option<&str> {
    let name = socket.file_name()?.to_str()?.strip_suffix(".sock")?;
    (name != NO_PROFILE).then_some(name)
}

/// A connection to a server: JSON-RPC in WebSocket frames.
struct Client {
    stream: BufReader<UnixStream>,
    last_id: u64,
    patience: Duration,
}

impl Client {
    fn connect(socket: &Path) -> io::Result<Self> {
        let stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(ANSWER_WITHIN))?;
        stream.set_write_timeout(Some(ANSWER_WITHIN))?;
        let mut client = Self {
            stream: BufReader::new(stream),
            last_id: 0,
            patience: ANSWER_WITHIN,
        };
        client.stream.get_mut().write_all(
            b"GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n\
              Connection: Upgrade\r\nSec-WebSocket-Key: YWdlbnQtc2Vzc2lvbi1ycGM=\r\n\
              Sec-WebSocket-Version: 13\r\n\r\n",
        )?;
        let mut line = String::new();
        client.stream.read_line(&mut line)?;
        if !line.contains(" 101 ") {
            return Err(io::Error::other("not a Codex server"));
        }
        while !line.trim().is_empty() {
            line.clear();
            client.stream.read_line(&mut line)?;
        }
        client.call(
            "initialize",
            json!({
                "clientInfo": {"name": "agent-session", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimentalApi": true},
            }),
        )?;
        client.send(&json!({"method": "initialized"}))?;
        Ok(client)
    }

    fn wait_for(&mut self, patience: Duration) -> io::Result<()> {
        self.patience = patience;
        self.stream.get_ref().set_read_timeout(Some(patience))
    }

    fn send(&mut self, message: &Value) -> io::Result<()> {
        self.send_frame(0x1, message.to_string().as_bytes())
    }

    fn send_frame(&mut self, opcode: u8, body: &[u8]) -> io::Result<()> {
        let mut frame = vec![0x80 | opcode];
        match body.len() {
            len @ 0..=125 => frame.push(0x80 | len as u8),
            len @ 126..=0xffff => {
                frame.push(0x80 | 126);
                frame.extend((len as u16).to_be_bytes());
            }
            len => {
                frame.push(0x80 | 127);
                frame.extend((len as u64).to_be_bytes());
            }
        }
        // Clients have to mask. Zeros leave the text as it is.
        frame.extend([0; 4]);
        frame.extend(body);
        self.stream.get_mut().write_all(&frame)
    }

    /// The next text message, put together from its frames.
    fn receive(&mut self) -> io::Result<Value> {
        let mut text = Vec::new();
        loop {
            let mut head = [0; 2];
            self.stream.read_exact(&mut head)?;
            let len = match head[1] & 0x7f {
                126 => {
                    let mut len = [0; 2];
                    self.stream.read_exact(&mut len)?;
                    u64::from(u16::from_be_bytes(len))
                }
                127 => {
                    let mut len = [0; 8];
                    self.stream.read_exact(&mut len)?;
                    u64::from_be_bytes(len)
                }
                len => u64::from(len),
            };
            if len + text.len() as u64 > MAX_MESSAGE {
                return Err(io::Error::other("message too long"));
            }
            let mut body = vec![0; len as usize];
            self.stream.read_exact(&mut body)?;
            match head[0] & 0x0f {
                0x0..=0x2 => text.extend(body),
                0x8 => return Err(io::ErrorKind::ConnectionAborted.into()),
                0x9 => {
                    self.send_frame(0xa, &body)?;
                    continue;
                }
                _ => continue,
            }
            if head[0] & 0x80 != 0 {
                return Ok(serde_json::from_slice(&text)?);
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> io::Result<Value> {
        self.last_id += 1;
        let id = self.last_id;
        self.send(&json!({"id": id, "method": method, "params": params}))?;
        let until = Instant::now() + self.patience;
        while Instant::now() < until {
            let mut answer = self.receive()?;
            // Notifications and requests to other clients come in between.
            if answer.get("method").is_some() || answer["id"] != json!(id) {
                continue;
            }
            if let Some(error) = answer.get("error") {
                let text = error["message"].as_str().unwrap_or("refused");
                return Err(io::Error::other(text.to_string()));
            }
            return Ok(answer["result"].take());
        }
        Err(io::ErrorKind::TimedOut.into())
    }
}

/// Everything a server has loaded, including helpers Codex starts itself.
fn read_threads(socket: &Path) -> io::Result<Vec<Value>> {
    let mut client = Client::connect(socket)?;
    let loaded = client.call("thread/loaded/list", json!({}))?;
    let mut threads = Vec::new();
    for id in loaded["data"].as_array().into_iter().flatten() {
        // One may close in between.
        if let Ok(mut answer) = client.call("thread/read", json!({"threadId": id})) {
            threads.push(answer["thread"].take());
        }
    }
    Ok(threads)
}

/// Sessions a server has open, by ID.
fn read_server(socket: &Path) -> io::Result<HashMap<String, LiveSession>> {
    let threads = read_threads(socket)?;
    Ok(threads.iter().filter_map(|thread| parse_thread(thread, socket)).collect())
}

fn parse_thread(thread: &Value, socket: &Path) -> Option<(String, LiveSession)> {
    // Codex uses short-lived threads itself, for example to find a title.
    if thread["ephemeral"] == json!(true) || thread["parentThreadId"].is_string() {
        return None;
    }
    let waits = |flags: &Value| flags.as_array().is_some_and(|flags| !flags.is_empty());
    let status = match thread["status"]["type"].as_str() {
        Some("notLoaded") => return None,
        Some("active") if waits(&thread["status"]["activeFlags"]) => LiveStatus::Waiting,
        Some("active") => LiveStatus::Working,
        Some("idle") => LiveStatus::Idle,
        _ => LiveStatus::Unknown,
    };
    let session = LiveSession {
        status,
        since_ms: thread["updatedAt"].as_u64().unwrap_or(0) * 1000,
        background: true,
        config_dir: socket.to_path_buf(),
        cwd: thread["cwd"].as_str().unwrap_or_default().to_string(),
        name: thread["name"].as_str().map(str::to_string),
    };
    Some((thread["id"].as_str()?.to_string(), session))
}

fn sockets(codex_home: &Path) -> Vec<PathBuf> {
    fs::read_dir(servers_dir(codex_home))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "sock"))
        .collect()
}

/// Sessions running in any of our servers. Servers that are gone are skipped.
pub fn read_live_sessions(codex_home: &Path) -> HashMap<String, LiveSession> {
    sockets(codex_home)
        .iter()
        .filter_map(|socket| read_server(socket).ok())
        .flatten()
        .collect()
}

/// Keeps asking the servers in a thread of its own, so a slow one never holds
/// up the screen.
#[derive(Default)]
pub struct Watcher {
    sessions: Arc<Mutex<HashMap<String, LiveSession>>>,
}

impl Watcher {
    pub fn start(codex_home: PathBuf) -> Self {
        let watcher = Self::default();
        let shared = Arc::downgrade(&watcher.sessions);
        std::thread::spawn(move || {
            while let Some(sessions) = shared.upgrade() {
                let mut now = read_live_sessions(&codex_home);
                {
                    let mut known = sessions.lock().unwrap_or_else(PoisonError::into_inner);
                    keep_since(&known, &mut now);
                    *known = now;
                }
                drop(sessions);
                std::thread::sleep(POLL_EVERY);
            }
        });
        watcher
    }

    pub fn sessions(&self) -> HashMap<String, LiveSession> {
        let sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.clone()
    }
}

/// The server does not say since when a status holds, so note the changes.
fn keep_since(before: &HashMap<String, LiveSession>, now: &mut HashMap<String, LiveSession>) {
    let clock = SystemTime::now().duration_since(UNIX_EPOCH);
    let clock = clock.map_or(0, |t| t.as_millis() as u64);
    for (id, session) in now {
        match before.get(id) {
            Some(known) if known.status == session.status => session.since_ms = known.since_ms,
            Some(_) => session.since_ms = clock,
            None => {}
        }
    }
}

/// Open a session in a server with the permissions of its profile. Codex would
/// otherwise go on with those it was recorded with, whatever the profile says,
/// and a window cannot change them. Fails unless they are in effect.
fn open(codex_home: &Path, socket: &Path, id: &str) -> Result<(), String> {
    let explain = |error: io::Error| error.to_string();
    let profile = socket_profile(socket);
    let approval = crate::router::codex_approval_policy(codex_home, profile);
    let sandbox = crate::router::codex_sandbox_mode(codex_home, profile);
    let mut client = Client::connect(socket).map_err(explain)?;
    let loaded = client.call("thread/loaded/list", json!({})).map_err(explain)?;
    if loaded["data"].as_array().is_some_and(|ids| ids.contains(&json!(id))) {
        // Running already, with whatever was chosen since.
        return Ok(());
    }
    let mut request = json!({"threadId": id, "approvalPolicy": approval, "excludeTurns": true});
    if let Some(sandbox) = &sandbox {
        request["sandbox"] = json!(sandbox);
    }
    client.wait_for(RESUME_WITHIN).map_err(explain)?;
    let opened = client.call("thread/resume", request).map_err(explain)?;
    let named = |mode: &str| mode.replace('-', "").to_lowercase();
    let in_effect = opened["sandbox"]["type"].as_str().map(named);
    if opened["approvalPolicy"] != json!(approval)
        || (sandbox.is_some() && in_effect != sandbox.as_deref().map(named))
    {
        return Err("The Codex server did not apply the permissions".into());
    }
    Ok(())
}

/// The one running session whose ID starts with `id`, optionally only if it
/// runs under `profile`.
fn find_running<'a>(
    running: &'a HashMap<String, LiveSession>,
    id: &str,
    profile: Option<&str>,
) -> Result<(&'a str, &'a LiveSession), String> {
    let mut fitting = running.iter().filter(|(known, _)| !id.is_empty() && known.starts_with(id));
    let (Some((known, session)), None) = (fitting.next(), fitting.next()) else {
        return Err(format!("No single running Codex session {id:?}"));
    };
    if profile.is_some() && session.profile() != profile {
        let other = session.profile().unwrap_or("no");
        return Err(format!("That session runs under {other} profile"));
    }
    Ok((known, session))
}

/// Give a running session a message, which it takes up when it is free.
/// Closed ones are left alone: they would start with their old permissions.
pub fn send(
    codex_home: &Path,
    id: &str,
    message: &str,
    profile: Option<&str>,
) -> Result<String, String> {
    let running = read_live_sessions(codex_home);
    let (id, session) = find_running(&running, id, profile)?;
    let sent = Command::new("codex")
        .args(["queue", "--remote"])
        .arg(format!("unix://{}", session.config_dir.display()))
        .args(["--thread", id, &format!("--message={message}"), "--resume"])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| error.to_string())?;
    if !sent.status.success() {
        return Err(String::from_utf8_lossy(&sent.stderr).trim().to_string());
    }
    Ok(id.to_string())
}

/// Stop what a session is doing. It stays open in its server.
fn interrupt(socket: &Path, id: &str) -> io::Result<()> {
    let mut client = Client::connect(socket)?;
    let read = client.call("thread/read", json!({"threadId": id, "includeTurns": true}))?;
    let turns = read["thread"]["turns"].as_array();
    let Some(turn) = turns.and_then(|turns| turns.last()) else {
        return Ok(());
    };
    let turn = json!({"threadId": id, "turnId": turn["id"]});
    client.call("turn/interrupt", turn).map(|_| ())
}

/// What a server needs to know about its profile. Chats send the rest, such as
/// model and permissions, themselves.
#[derive(Debug, Default, PartialEq)]
struct Settings {
    arguments: Vec<String>,
    /// Header values can be secrets. Other users can see arguments but not
    /// the environment.
    environment: Vec<(String, String)>,
}

impl Settings {
    fn add(&mut self, key: &str, value: &toml::Value) {
        self.arguments.extend(["-c".to_string(), format!("{key}={value}")]);
    }
}

/// Apply a `-c key=value` argument the way Codex does.
fn apply_override(profile: &mut toml::Table, setting: &str) -> Result<(), String> {
    let (path, value) = setting.split_once('=').ok_or("Unsupported -c argument")?;
    let value = format!("v = {value}")
        .parse::<toml::Table>()
        .ok()
        .and_then(|mut table| table.remove("v"))
        .unwrap_or_else(|| value.into());
    let (parents, key) = path.trim().rsplit_once('.').unwrap_or(("", path.trim()));
    let mut table = profile;
    for parent in parents.split('.').filter(|parent| !parent.is_empty()) {
        table = table
            .entry(parent)
            .or_insert_with(|| toml::Table::new().into())
            .as_table_mut()
            .ok_or("Unsupported -c argument")?;
    }
    table.insert(key.to_string(), value);
    Ok(())
}

fn profile_settings(source: &str, overrides: &[String]) -> Result<Settings, String> {
    // Settings of a provider that say nothing worth hiding.
    const PLAIN: [&str; 12] = [
        "name",
        "base_url",
        "wire_api",
        "env_key",
        "env_key_instructions",
        "requires_openai_auth",
        "supports_websockets",
        "request_max_retries",
        "stream_max_retries",
        "stream_idle_timeout_ms",
        "websocket_connect_timeout_ms",
        "env_http_headers",
    ];
    let mut profile: toml::Table = source.parse().map_err(|_| "Unreadable profile".to_string())?;
    for setting in overrides {
        apply_override(&mut profile, setting)?;
    }
    let mut settings = Settings::default();
    for key in ["model", "model_catalog_json", "model_provider"] {
        if let Some(value) = profile.get(key) {
            settings.add(key, value);
        }
    }
    let Some(providers) = profile.get("model_providers") else {
        return Ok(settings);
    };
    for (name, provider) in providers.as_table().into_iter().flatten() {
        let plain_name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
        if name.is_empty() || !name.chars().all(plain_name) {
            return Err(format!("Unsupported provider name {name:?}"));
        }
        let mut headers = toml::Table::new();
        for (key, value) in provider.as_table().into_iter().flatten() {
            if key == "http_headers" {
                if value.as_table().is_some_and(|headers| headers.is_empty()) {
                    settings.add(&format!("model_providers.{name}.{key}"), value);
                }
                for (header, value) in value.as_table().into_iter().flatten() {
                    let variable = format!("AGENT_SESSION_HEADER_{}", settings.environment.len());
                    let value = value.as_str().ok_or("Unsupported header value")?;
                    settings.environment.push((variable.clone(), value.to_string()));
                    headers.insert(header.clone(), variable.into());
                }
                continue;
            }
            if !PLAIN.contains(&key.as_str()) || value.as_str().is_some_and(|v| v.contains('@')) {
                return Err(format!("Unsupported provider setting {key:?}"));
            }
            if key == "env_http_headers" {
                headers.extend(value.as_table().cloned().unwrap_or_default());
            } else {
                settings.add(&format!("model_providers.{name}.{key}"), value);
            }
        }
        if !headers.is_empty() {
            let key = format!("model_providers.{name}.env_http_headers");
            settings.add(&key, &headers.into());
        }
    }
    Ok(settings)
}

/// What a server was started with. It has to be replaced when this changes,
/// for example after an update of Codex or with a new key.
fn fingerprint(settings: &Settings, codex: &Path) -> String {
    let mut hasher = DefaultHasher::new();
    (&settings.arguments, &settings.environment).hash(&mut hasher);
    let program = codex.canonicalize().unwrap_or_else(|_| codex.to_path_buf());
    program.metadata().and_then(|file| file.modified()).ok().hash(&mut hasher);
    program.hash(&mut hasher);
    // Any variable the settings mention, such as the one with the key.
    for word in settings.arguments.iter().flat_map(|argument| argument.split('"')) {
        let name = |c: char| c.is_ascii_alphanumeric() || c == '_';
        if !word.is_empty() && word.chars().all(name) {
            std::env::var_os(word).hash(&mut hasher);
        }
    }
    format!("{:016x}", hasher.finish())
}

/// Wait for a lock, or only try to get it. Closing the file lets go of it.
fn lock(path: &Path, how: libc::c_int) -> io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    if unsafe { libc::flock(file.as_raw_fd(), how) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

/// Held while a server is started, stopped or joined.
fn lock_server(socket: &Path) -> io::Result<fs::File> {
    lock(&socket.with_extension("lock"), libc::LOCK_EX)
}

/// The process that listens on a socket.
fn server_process(socket: &Path) -> io::Result<libc::pid_t> {
    let stream = UnixStream::connect(socket)?;
    #[cfg(target_os = "macos")]
    let (level, option, mut peer) = (libc::SOL_LOCAL, libc::LOCAL_PEERPID, 0 as libc::pid_t);
    #[cfg(not(target_os = "macos"))]
    let (level, option, mut peer) = (libc::SOL_SOCKET, libc::SO_PEERCRED, unsafe {
        std::mem::zeroed::<libc::ucred>()
    });
    let mut size = std::mem::size_of_val(&peer) as libc::socklen_t;
    let peer_at = std::ptr::addr_of_mut!(peer).cast();
    if unsafe { libc::getsockopt(stream.as_raw_fd(), level, option, peer_at, &mut size) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(target_os = "macos")]
    return Ok(peer);
    #[cfg(not(target_os = "macos"))]
    Ok(peer.pid)
}

/// Stop a server unless someone looks at it or something in it is at work.
/// Conversations are on disk. The caller holds the server's lock.
fn stop_unused(socket: &Path) -> Result<(), String> {
    let explain = |error: io::Error| error.to_string();
    let _windows = lock(&socket.with_extension("windows"), libc::LOCK_EX | libc::LOCK_NB)
        .map_err(|_| "The Codex server is in use")?;
    let idle = |thread: &Value| thread["status"]["type"] != json!("active");
    if !read_threads(socket).map_err(explain)?.iter().all(idle) {
        return Err("The Codex server is at work".into());
    }
    let process = server_process(socket).map_err(explain)?;
    if process <= 1 || unsafe { libc::kill(process, libc::SIGTERM) } != 0 {
        return Err("The Codex server cannot be stopped".into());
    }
    let until = Instant::now() + START_WITHIN;
    while Instant::now() < until {
        if UnixStream::connect(socket).is_err() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("The Codex server did not stop".into())
}

/// Close a session: end what it is doing, and its server when only closed ones
/// are left there.
pub fn close(socket: &Path, id: &str, closed: &HashSet<String>) {
    let _ = interrupt(socket, id);
    // The window needs a moment to go away.
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(300));
        let Ok(_lock) = lock_server(socket) else { return };
        match read_server(socket) {
            Ok(open) if open.keys().all(|id| closed.contains(id)) => {}
            _ => return,
        }
        if stop_unused(socket).is_ok() {
            return;
        }
    }
}

/// Make sure that the server behind `socket` runs with these settings. The
/// caller holds its lock.
fn ensure(codex: &Path, socket: &Path, settings: Settings) -> Result<(), String> {
    let explain = |error: io::Error| error.to_string();
    let fingerprint = fingerprint(&settings, codex);
    let note = socket.with_extension("settings");
    if Client::connect(socket).is_ok() {
        if fs::read_to_string(&note).is_ok_and(|known| known == fingerprint) {
            return Ok(());
        }
        stop_unused(socket)?;
    }
    // Left behind by a server that is gone.
    let _ = fs::remove_file(socket);
    fs::write(note, fingerprint).map_err(explain)?;
    let log = fs::File::create(socket.with_extension("log")).map_err(explain)?;
    let mut command = Command::new(codex);
    command
        .args(&settings.arguments)
        .args(["app-server", "--listen"])
        .arg(format!("unix://{}", socket.display()))
        .envs(settings.environment)
        .current_dir(socket.parent().unwrap_or(Path::new("/")))
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(explain)?)
        .stderr(log);
    // Without the terminal, or closing it would end the server.
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let mut server = command.spawn().map_err(explain)?;
    let until = Instant::now() + START_WITHIN;
    while Instant::now() < until {
        if Client::connect(socket).is_ok() {
            return Ok(());
        }
        if let Ok(Some(status)) = server.try_wait() {
            return Err(format!("The Codex server ended ({status})"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = server.kill();
    Err("The Codex server did not start in time".into())
}

/// The arguments of `codex` that a chat in a server can have.
#[derive(Debug, Default, PartialEq)]
struct Launch {
    profile: Option<String>,
    resume: Option<String>,
    overrides: Vec<String>,
    /// Arguments for the window onto the server.
    window: Vec<String>,
}

impl Launch {
    /// `None` when there is anything else, which only `codex` itself knows.
    fn parse(arguments: &[String]) -> Option<Self> {
        let mut launch = Self::default();
        let mut approval = Vec::new();
        let mut words = arguments.iter();
        while let Some(word) = words.next() {
            let value = words.next()?;
            let pair = [word.clone(), value.clone()];
            match word.as_str() {
                "--profile" | "-p" => launch.profile = Some(value.clone()),
                "-c" => launch.overrides.push(value.clone()),
                "-a" => {
                    approval.extend(pair);
                    continue;
                }
                "resume" if !value.starts_with('-') && words.len() == 0 => {
                    launch.resume = Some(value.clone());
                }
                _ => return None,
            }
            launch.window.extend(pair);
        }
        // For existing sessions the server applies the policy, windows may not.
        if launch.resume.is_none() {
            launch.window.splice(0..0, approval);
        }
        Some(launch)
    }
}

/// Find the server for a chat, start it if needed, and open the session there.
/// Also returns the lock that shows that the server has a window.
fn join(codex_home: &Path, codex: &Path, launch: &Launch) -> Result<(PathBuf, fs::File), String> {
    let explain = |error: io::Error| error.to_string();
    let profile = launch.profile.as_deref();
    if profile.is_some_and(|name| !crate::profiles::valid_name(name)) {
        return Err("Invalid profile name".into());
    }
    let dir = servers_dir(codex_home);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(explain)?;
    let own = socket_path(codex_home, profile);
    let window = |socket: &Path| {
        lock(&socket.with_extension("windows"), libc::LOCK_SH).map_err(explain)
    };

    // Two servers must never have the same session. An idle one can move to the
    // server it belongs to now if its old one is free to stop.
    let mut loaded = false;
    if let Some(id) = &launch.resume {
        for socket in sockets(codex_home) {
            let _lock = lock_server(&socket).map_err(explain)?;
            let Ok(open) = read_server(&socket) else { continue };
            let Some(session) = open.get(id) else { continue };
            let idle = session.status == LiveStatus::Idle;
            if socket == own && idle {
                loaded = true;
            } else if !idle || stop_unused(&socket).is_err() {
                return Ok((socket.clone(), window(&socket)?));
            }
        }
    }

    let _lock = lock_server(&own).map_err(explain)?;
    let source = match profile {
        Some(name) => {
            fs::read_to_string(codex_home.join(format!("{name}.config.toml"))).map_err(explain)?
        }
        None => String::new(),
    };
    let overrides: Vec<_> = launch
        .overrides
        .iter()
        .filter(|setting| setting.starts_with("model"))
        .cloned()
        .collect();
    let current = profile_settings(&source, &overrides)
        .and_then(|settings| ensure(codex, &own, settings));
    if let Err(error) = current {
        // Still better there than a second time elsewhere.
        return match loaded && Client::connect(&own).is_ok() {
            true => Ok((own.clone(), window(&own)?)),
            false => Err(error),
        };
    }
    if let Some(id) = &launch.resume {
        open(codex_home, &own, id)?;
    }
    let window = window(&own)?;
    Ok((own, window))
}

/// A folder with a `codex` that starts [`launch`]. First in the `PATH`, it gets
/// what the user's own shell functions and wrappers make of a command, with
/// the keys they set.
pub fn stand_in(codex_home: &Path) -> io::Result<PathBuf> {
    let dir = servers_dir(codex_home).join("bin");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let program = std::env::current_exe()?;
    let program = program.to_string_lossy().replace('\'', "'\\''");
    let script = format!("#!/bin/sh\nexec '{program}' codex launch -- \"$@\"\n");
    let file = dir.join("codex");
    if !fs::read_to_string(&file).is_ok_and(|known| known == script) {
        let new = dir.join(format!("codex.{}", std::process::id()));
        fs::write(&new, script)?;
        fs::set_permissions(&new, fs::Permissions::from_mode(0o700))?;
        fs::rename(new, file)?;
    }
    Ok(dir)
}

/// Become `codex`: as a window onto a server if possible, else by itself.
/// Only returns when that fails.
pub fn launch(codex_home: &Path, arguments: &[String]) -> String {
    let stand_in = servers_dir(codex_home).join("bin");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<_> = std::env::split_paths(&path).filter(|dir| *dir != stand_in).collect();
    let Some(codex) = dirs.iter().map(|dir| dir.join("codex")).find(|file| file.is_file()) else {
        return "codex: command not found".into();
    };
    let mut command = Command::new(&codex);
    command.arg0("codex");
    if let Ok(path) = std::env::join_paths(&dirs) {
        command.env("PATH", path);
    }
    let screen = |text: &str| {
        print!("{text}");
        let _ = io::stdout().flush();
    };
    let joined = Launch::parse(arguments).and_then(|launch| {
        screen("Starting...");
        let joined = join(codex_home, &codex, &launch);
        screen("\r\x1b[K");
        match joined {
            Ok(joined) => Some((launch, joined)),
            Err(error) => {
                let _ = fs::write(servers_dir(codex_home).join("last-error.log"), error);
                None
            }
        }
    });
    // Keeps the lock while the window is open.
    let mut _window = None;
    match joined {
        Some((launch, (socket, lock))) => {
            unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_SETFD, 0) };
            _window = Some(lock);
            command
                .arg("--remote")
                .arg(format!("unix://{}", socket.display()))
                .args(&launch.window);
            if launch.resume.is_none() {
                // Else new sessions start in the folder of the server.
                command.arg("-C").arg(std::env::current_dir().unwrap_or_default());
            }
            // Tells our pane that a server does the work.
            screen(&format!("\x1b]{};codex\x07", crate::tui::SESSION_OSC));
        }
        None => {
            command.args(arguments);
        }
    }
    command.exec().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    /// A server that answers `calls` requests per connection.
    fn serve(socket: &Path, answer: fn(&str, &Value) -> Value) {
        let listener = UnixListener::bind(socket).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = BufReader::new(stream.unwrap());
                let mut line = String::new();
                while stream.read_line(&mut line).unwrap_or(0) > 2 {
                    line.clear();
                }
                let hello = b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\n\r\n";
                let _ = stream.get_mut().write_all(hello);
                let mut client = Client { stream, last_id: 0, patience: ANSWER_WITHIN };
                while let Ok(request) = client.receive_masked() {
                    let Some(id) = request.get("id") else { continue };
                    let method = request["method"].as_str().unwrap();
                    let note = json!({"method": "thread/started", "params": {}}).to_string();
                    let reply = json!({"id": id, "result": answer(method, &request["params"])});
                    client.reply(note.as_bytes());
                    client.reply(reply.to_string().as_bytes());
                }
            }
        });
    }

    impl Client {
        fn receive_masked(&mut self) -> io::Result<Value> {
            let mut head = [0; 2];
            self.stream.read_exact(&mut head)?;
            let mut len = u64::from(head[1] & 0x7f);
            if len == 126 {
                let mut long = [0; 2];
                self.stream.read_exact(&mut long)?;
                len = u64::from(u16::from_be_bytes(long));
            }
            let mut body = vec![0; len as usize + 4];
            self.stream.read_exact(&mut body)?;
            if head[0] & 0x0f == 0xa {
                return self.receive_masked();
            }
            Ok(serde_json::from_slice(&body[4..])?)
        }

        /// In two frames with a ping in between, as servers may do.
        fn reply(&mut self, body: &[u8]) {
            let (first, second) = body.split_at(body.len() / 2);
            let mut frames = Vec::new();
            for (opcode, part) in [(0x01, first), (0x89, &b"hi"[..]), (0x80, second)] {
                frames.extend([opcode, 126]);
                frames.extend((part.len() as u16).to_be_bytes());
                frames.extend(part);
            }
            let _ = self.stream.get_mut().write_all(&frames);
        }
    }

    #[test]
    fn reads_what_sessions_are_doing() {
        let home = tempfile::Builder::new().prefix("cx").tempdir_in("/tmp").unwrap();
        fs::create_dir(servers_dir(home.path())).unwrap();
        serve(&socket_path(home.path(), Some("home")), |method, params| match method {
            "thread/loaded/list" => json!({"data": ["busy", "asks", "quiet", "title", "gone"]}),
            "thread/read" => {
                let id = params["threadId"].as_str().unwrap();
                let status = match id {
                    "busy" => json!({"type": "active", "activeFlags": []}),
                    "asks" => json!({"type": "active", "activeFlags": ["waitingOnApproval"]}),
                    "gone" => json!({"type": "notLoaded"}),
                    _ => json!({"type": "idle"}),
                };
                json!({"thread": {"id": id, "status": status, "ephemeral": id == "title",
                    "cwd": "/tmp", "updatedAt": 7, "name": null}})
            }
            _ => json!({}),
        });
        // Nobody listens here any more.
        drop(UnixListener::bind(socket_path(home.path(), None)).unwrap());

        let live = read_live_sessions(home.path());
        let status = |id: &str| live.get(id).map(|session| session.status);
        assert_eq!(live.len(), 3, "{live:?}");
        assert_eq!(status("busy"), Some(LiveStatus::Working));
        assert_eq!(status("asks"), Some(LiveStatus::Waiting));
        assert_eq!(status("quiet"), Some(LiveStatus::Idle));
        assert_eq!(live["busy"].profile(), Some("home"));
        assert!(live["busy"].background && live["busy"].is_codex());
        assert_eq!(live["busy"].since_ms, 7000);

        let found = |id, profile| find_running(&live, id, profile).map(|(id, _)| id);
        assert_eq!(found("bu", None), Ok("busy"));
        assert_eq!(found("busy", Some("home")), Ok("busy"));
        assert!(found("busy", Some("office")).unwrap_err().contains("home"));
        assert!(found("", None).is_err() && found("gone", None).is_err());

        let mut now = live.clone();
        now.get_mut("busy").unwrap().since_ms = 9000;
        now.get_mut("asks").unwrap().status = LiveStatus::Idle;
        keep_since(&live, &mut now);
        assert_eq!(now["busy"].since_ms, 7000, "same status, same start");
        assert!(now["asks"].since_ms > 9000);
    }

    #[test]
    fn sessions_open_with_the_permissions_of_their_profile() {
        let home = tempfile::Builder::new().prefix("cx").tempdir_in("/tmp").unwrap();
        fs::create_dir(servers_dir(home.path())).unwrap();
        let profile = "approval_policy = \"on-request\"\nsandbox_mode = \"read-only\"\n";
        for name in ["obeys", "ignores"] {
            fs::write(home.path().join(format!("{name}.config.toml")), profile).unwrap();
        }
        let socket = |name| socket_path(home.path(), Some(name));
        serve(&socket("obeys"), |method, params| match method {
            "thread/loaded/list" => json!({"data": ["running"]}),
            "thread/resume" => {
                assert_eq!(params["sandbox"], "read-only");
                json!({"approvalPolicy": params["approvalPolicy"], "sandbox": {"type": "readOnly"}})
            }
            _ => json!({}),
        });
        serve(&socket("ignores"), |method, _| match method {
            "thread/loaded/list" => json!({"data": ["running"]}),
            _ => json!({"approvalPolicy": "on-request", "sandbox": {"type": "dangerFullAccess"}}),
        });
        assert_eq!(open(home.path(), &socket("obeys"), "closed"), Ok(()));
        assert!(open(home.path(), &socket("ignores"), "closed").is_err());
        assert_eq!(open(home.path(), &socket("ignores"), "running"), Ok(()));
    }

    #[test]
    fn servers_get_their_provider_but_no_secrets_in_arguments() {
        let settings = profile_settings(
            "model = \"m\"\nmodel_provider = \"acme\"\napproval_policy = \"never\"\n\
             [model_providers.acme]\nname = \"Acme\"\nenv_key = \"ACME_KEY\"\n\
             http_headers = { \"x-team\" = \"hidden\" }\nenv_http_headers = { \"x-user\" = \"ME\" }\n",
            &[],
        )
        .unwrap();
        let arguments = settings.arguments.join(" ");
        assert!(arguments.contains("-c model_provider=\"acme\""), "{arguments}");
        assert!(arguments.contains("-c model_providers.acme.env_key=\"ACME_KEY\""));
        assert!(!arguments.contains("hidden") && !arguments.contains("approval_policy"));
        assert!(arguments.contains("x-user") && arguments.contains("x-team"));
        let header = ("AGENT_SESSION_HEADER_0".to_string(), "hidden".to_string());
        assert_eq!(settings.environment, [header]);

        // Wrappers of the user may point a provider somewhere else.
        let source = "[model_providers.acme]\nbase_url = \"http://proxy\"\n\
                      http_headers = { \"x-team\" = \"hidden\" }";
        let changes = ["model_providers.acme.base_url=\"https://direct\"", "model_providers.acme.http_headers={}"];
        let settings = profile_settings(source, &changes.map(String::from)).unwrap();
        let arguments = settings.arguments.join(" ");
        assert!(arguments.contains("base_url=\"https://direct\"") && !arguments.contains("proxy"));
        assert!(arguments.contains("http_headers={") && settings.environment.is_empty());

        for refused in [
            "[model_providers.a]\nexperimental_bearer_token = \"hidden\"",
            "[model_providers.a]\nbase_url = \"https://me:hidden@example.com\"",
            "[model_providers.\"a.b\"]\nname = \"x\"",
            "not toml",
        ] {
            let error = profile_settings(refused, &[]).unwrap_err();
            assert!(!error.contains("hidden"));
        }
        assert_eq!(profile_settings("[tui]\nx = 1", &[]).unwrap(), Settings::default());
        assert_eq!(socket_profile(&socket_path(Path::new("/x"), None)), None);
    }

    #[test]
    fn servers_in_use_are_not_stopped() {
        let home = tempfile::Builder::new().prefix("cx").tempdir_in("/tmp").unwrap();
        let socket = home.path().join("home.sock");
        serve(&socket, |method, _| match method {
            "thread/loaded/list" => json!({"data": ["busy"]}),
            "thread/read" => json!({"thread": {"id": "busy", "status": {"type": "active"}}}),
            _ => json!({}),
        });
        assert_eq!(server_process(&socket).unwrap(), std::process::id() as libc::pid_t);
        assert!(stop_unused(&socket).unwrap_err().contains("at work"));
        let _window = lock(&socket.with_extension("windows"), libc::LOCK_SH).unwrap();
        assert!(stop_unused(&socket).unwrap_err().contains("in use"));
    }

    #[test]
    fn only_known_arguments_run_in_a_server() {
        let parse = |line: &str| Launch::parse(&line.split(' ').map(String::from).collect::<Vec<_>>());
        let launch = parse("-c x=1 --profile home -a on-request resume abc").unwrap();
        assert_eq!(launch.profile.as_deref(), Some("home"));
        assert_eq!(launch.resume.as_deref(), Some("abc"));
        assert_eq!(launch.window.join(" "), "-c x=1 --profile home resume abc");
        let new = parse("--profile home -a on-request").unwrap();
        assert_eq!(new.window.join(" "), "-a on-request --profile home");
        assert_eq!(Launch::parse(&[]), Some(Launch::default()));
        for other in ["fork abc -m x", "resume --last", "--yolo resume abc", "-s read-only", "hello"] {
            assert_eq!(parse(other), None, "{other}");
        }
    }
}
