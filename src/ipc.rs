//! Named-pipe server for the WinUI window. docs/IPC.md is the contract.
//!
//! Pipe `\\.\pipe\synka-ui-<user SID>`, DACL "D:P(A;;GA;;;<SID>)" (current user only).
//! UTF-8, one JSON object per line in both directions. Commands are forwarded to the engine
//! through `TrayCmd`. Events come from `IpcHub` (a broadcast channel). The hub also caches the
//! last status, settings and projects and keeps the last 200 activity items, so `hello` can be
//! answered without asking the engine.

use crate::app::{
    AccountStatus, ActivityItem, HubList, Secret, SettingsView, SignInKey, Status, StreamBimLogin,
    StreamBimServer, TrayCmd, UiMsg,
};
use crate::config;
use crate::model::{HubInfo, ProjectInfo, Provider};
use crate::streambim_auth::{server_from_region, server_from_url, valid_key};
use crate::sync::sanitize_name;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::{broadcast, mpsc::UnboundedSender};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};

/// Longest accepted command line (bytes, without the newline).
pub const MAX_LINE: usize = 64 * 1024;
const ACTIVITY_CAP: usize = 200;
const EVENT_CAP: usize = 256;
const CLIENT_VALIDATION_CAP: usize = 16;

/// Commands from the UI. `id` is read separately (optional, echoed in the ack).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Hello {
        #[serde(default)]
        version: Option<String>,
    },
    /// ACC/Interaxo need no fields. StreamBIM needs exactly one of `region` or `url`, plus
    /// `username` and `password`.
    SignIn {
        #[serde(default)]
        provider: Option<String>,
        #[serde(default)]
        region: Option<String>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        username: Option<String>,
        #[serde(default)]
        password: Option<Secret>,
    },
    SignInMfa {
        provider: String,
        #[serde(default)]
        account: Option<String>,
        code: Secret,
    },
    CancelSignIn {
        provider: String,
        #[serde(default)]
        account: Option<String>,
    },
    SignOut {
        #[serde(default)]
        provider: Option<String>,
        #[serde(default)]
        account: Option<String>,
    },
    #[serde(rename = "streambim_regions")]
    StreamBimRegions,
    TestApsClientId {
        client_id: String,
        request_id: String,
    },
    CancelApsClientIdTest {
        request_id: String,
    },
    SyncNow,
    OpenFolder {
        #[serde(default)]
        path: Option<String>,
    },
    OpenLog,
    RefreshProjects,
    SetProject {
        hub_id: String,
        project_id: String,
        subscribe: bool,
    },
    SetSetting {
        key: String,
        value: Value,
    },
    FreeUpSpace {
        #[serde(default)]
        project_id: Option<String>,
    },
    CheckUpdates,
    InstallUpdate,
    RetryFailed,
    RetryJob {
        job_id: i64,
    },
    ClearActivity,
    ExportDiagnostics,
    Reset {
        #[serde(default)]
        project_id: Option<String>,
        #[serde(default)]
        path: Option<String>,
    },
    ConfirmDeletes {
        project_id: String,
        confirm: bool,
    },
    ResetAll,
    MoveSyncRoot {
        path: String,
    },
    QuitEngine,
}

/// Event fan-out and the caches that answer `hello`.
pub struct IpcHub {
    events: broadcast::Sender<Arc<str>>,
    sync_root: PathBuf,
    /// False in the ACC-only build: StreamBIM sign-in, codes and the region list are refused.
    streambim_offered: bool,
    /// `Config::interaxo_on`. While false, Interaxo sign-in and `interaxo_*` settings are refused.
    interaxo_enabled: bool,
    cache: Mutex<Cache>,
    clients: AtomicUsize,
}

#[derive(Default)]
struct Cache {
    status: Option<Value>,
    settings: Option<Value>,
    projects: Option<Value>,
    /// The pending `sign_in_progress` (`browser` or `mfa_required`) of each provider, and of each
    /// StreamBIM account. A reconnecting window needs it to reopen the MFA dialog or show the wait
    /// for the browser.
    sign_in: HashMap<SignInKey, Value>,
    aps_client_id_validation: VecDeque<Value>,
    /// Newest first.
    activity: VecDeque<ActivityItem>,
}

impl IpcHub {
    /// A hub of the default build: StreamBIM offered, Interaxo as `interaxo_enabled`.
    #[cfg(test)]
    pub fn new(sync_root: PathBuf, interaxo_enabled: bool) -> IpcHub {
        IpcHub::offering(sync_root, true, interaxo_enabled)
    }

    /// A hub that offers StreamBIM and Interaxo as given (ACC always).
    pub fn offering(sync_root: PathBuf, streambim_offered: bool, interaxo_enabled: bool) -> IpcHub {
        let (events, _) = broadcast::channel(EVENT_CAP);
        IpcHub {
            events,
            sync_root,
            streambim_offered,
            interaxo_enabled,
            cache: Mutex::new(Cache::default()),
            clients: AtomicUsize::new(0),
        }
    }

    /// Whether this hub takes sign-ins for a provider (`Ctx::offers`, as known at start).
    fn offers(&self, provider: Provider) -> bool {
        match provider {
            Provider::Acc => true,
            Provider::StreamBim => self.streambim_offered,
            Provider::Interaxo => self.interaxo_enabled,
        }
    }

    /// Number of connected UI clients (the tray shows a fallback message box when 0).
    pub fn client_count(&self) -> usize {
        self.clients.load(Ordering::Relaxed)
    }

    fn cache(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Called by `UiSender::send` for every engine message.
    pub fn on_msg(&self, m: &UiMsg) {
        match m {
            UiMsg::Status(s) => {
                let v = status_json(s);
                self.cache().status = Some(v.clone());
                self.emit(&v);
            }
            UiMsg::Projects { hubs, loading } => {
                let v = projects_json(hubs, *loading, &self.sync_root);
                self.cache().projects = Some(v.clone());
                self.emit(&v);
            }
            UiMsg::Notify {
                title,
                body,
                severity,
            } => {
                self.emit(&json!({
                    "type": "notify",
                    "title": title,
                    "body": body,
                    "severity": severity.as_str(),
                }));
            }
            UiMsg::Update {
                available,
                version,
                error,
                installing,
            } => {
                self.emit(&json!({
                    "type": "update",
                    "available": available,
                    "version": version,
                    "error": error,
                    "installing": installing,
                }));
            }
            UiMsg::Settings(s) => {
                let v = settings_json(s);
                self.cache().settings = Some(v.clone());
                self.emit(&v);
            }
            UiMsg::SignInProgress {
                provider,
                account,
                state,
                error,
            } => {
                let v = json!({
                    "type": "sign_in_progress",
                    "provider": provider.as_str(),
                    "account": account,
                    "state": state,
                    "error": error,
                });
                {
                    let key: SignInKey = (*provider, account.clone());
                    let mut cache = self.cache();
                    if matches!(*state, "browser" | "mfa_required") {
                        cache.sign_in.insert(key, v.clone());
                    } else {
                        // signed_in, failed or cancelled: the wait is over.
                        cache.sign_in.remove(&key);
                    }
                }
                self.emit(&v);
            }
            UiMsg::StreamBimRegions(regions) => {
                self.emit(&json!({
                    "type": "streambim_regions",
                    "regions": regions,
                }));
            }
            UiMsg::ApsClientIdValidation {
                request_id,
                state,
                error,
            } => {
                let v = json!({
                    "type": "aps_client_id_validation",
                    "request_id": request_id,
                    "state": state,
                    "error": error,
                });
                {
                    let mut cache = self.cache();
                    cache
                        .aps_client_id_validation
                        .retain(|event| event["request_id"] != *request_id);
                    cache.aps_client_id_validation.push_back(v.clone());
                    while cache.aps_client_id_validation.len() > CLIENT_VALIDATION_CAP {
                        cache.aps_client_id_validation.pop_front();
                    }
                }
                self.emit(&v);
            }
            UiMsg::Activity(item) => {
                {
                    let mut c = self.cache();
                    c.activity.push_front(item.clone());
                    c.activity.truncate(ACTIVITY_CAP);
                }
                self.emit(&json!({ "type": "activity_item", "item": item }));
            }
            // A Windows notification for when no window is open; a window shows `update`.
            UiMsg::UpdateNotice { .. } => {}
        }
    }

    fn emit(&self, v: &Value) {
        let mut line = v.to_string();
        line.push('\n');
        // No receivers (no UI open) is normal: ignore the error.
        let _ = self.events.send(Arc::from(line));
    }

    /// Cancellation is idempotent: a late cancel must not replace an already saved result.
    pub(crate) fn replay_client_validation_result(&self, request_id: &str) -> bool {
        let result = self
            .cache()
            .aps_client_id_validation
            .iter()
            .rev()
            .find(|event| {
                event["request_id"] == request_id
                    && matches!(
                        event["state"].as_str(),
                        Some("saved" | "failed" | "cancelled")
                    )
            })
            .cloned();
        if let Some(result) = result {
            self.emit(&result);
            true
        } else {
            false
        }
    }

    fn clear_activity(&self) {
        self.cache().activity.clear();
        self.emit(&json!({ "type": "activity", "items": [] }));
    }

    /// The `hello` replies: status, pending sign-in progress, settings (when known), projects,
    /// activity (newest first).
    pub fn snapshot(&self) -> Vec<String> {
        let c = self.cache();
        let status = c.status.clone().unwrap_or_else(|| {
            let mut accounts = vec![AccountStatus::signed_out(Provider::Acc)];
            if self.interaxo_enabled {
                accounts.push(AccountStatus::signed_out(Provider::Interaxo));
            }
            status_json(&Status {
                text: "Logga in".into(),
                state: "signed_out",
                sync_root: self.sync_root.display().to_string(),
                engine_version: env!("CARGO_PKG_VERSION").into(),
                accounts,
                ..Default::default()
            })
        });
        let mut out = vec![status];
        // Provider order, then account key (ACC and Interaxo have no account).
        let mut waits: Vec<(usize, &Option<String>, &Value)> = c
            .sign_in
            .iter()
            .map(|((provider, account), v)| {
                let rank = Provider::ALL
                    .iter()
                    .position(|p| p == provider)
                    .unwrap_or(0);
                (rank, account, v)
            })
            .collect();
        waits.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        out.extend(waits.into_iter().map(|(_, _, v)| v.clone()));
        if let Some(s) = &c.settings {
            out.push(s.clone());
        }
        out.push(
            c.projects
                .clone()
                .unwrap_or_else(|| json!({ "type": "projects", "loading": false, "hubs": [] })),
        );
        out.extend(c.aps_client_id_validation.iter().cloned());
        out.push(json!({ "type": "activity", "items": c.activity.iter().collect::<Vec<_>>() }));
        out.into_iter()
            .map(|v| {
                let mut s = v.to_string();
                s.push('\n');
                s
            })
            .collect()
    }
}

fn status_json(s: &Status) -> Value {
    json!({
        "type": "status",
        "signed_in": s.accounts.iter().any(|a| a.signed_in),
        "user": s.user.as_ref().map(|u| json!({ "name": u.name, "email": u.email })),
        "state": s.state,
        "text": s.text,
        "error": s.error,
        "pending_jobs": s.pending_jobs,
        "failed_jobs": s.failed_jobs,
        "transfers": s.transfers,
        "sync_root": s.sync_root,
        "held_deletes": s.held_deletes,
        "failed": s.failed,
        "offline_projects": s.offline_projects,
        "checking": s.checking,
        "next_check_ms": s.next_check_ms,
        "last_check_ms": s.last_check_ms,
        "local_bytes": s.local_bytes,
        "engine_version": s.engine_version,
        "accounts": s.accounts.iter().map(account_json).collect::<Vec<Value>>(),
        "queue": s.queue,
    })
}

/// One `status.accounts` entry. The user is name and e-mail only, never the user id.
fn account_json(a: &AccountStatus) -> Value {
    json!({
        "provider": a.provider.as_str(),
        "account": a.account,
        "label": a.label,
        "configured": a.configured,
        "signed_in": a.signed_in,
        "signing_in": a.signing_in,
        "user": a.user.as_ref().map(|u| json!({ "name": u.name, "email": u.email })),
        "host": a.host,
    })
}

fn settings_json(s: &SettingsView) -> Value {
    let mut v = serde_json::to_value(s).unwrap_or(Value::Null);
    v["type"] = json!("settings");
    v
}

fn projects_json(hubs: &HubList, loading: bool, root: &Path) -> Value {
    let mut sorted: Vec<&(HubInfo, Vec<(ProjectInfo, bool)>)> = hubs.iter().collect();
    sorted.sort_by_key(|(h, _)| h.name.to_lowercase());
    let hubs_json: Vec<Value> = sorted
        .into_iter()
        .map(|(h, ps)| {
            let hub_dir = root.join(sanitize_name(&h.name));
            let mut ps: Vec<&(ProjectInfo, bool)> = ps.iter().collect();
            ps.sort_by_key(|(p, _)| p.name.to_lowercase());
            let projects: Vec<Value> = ps
                .into_iter()
                .map(|(p, subscribed)| {
                    let local_path = if *subscribed {
                        Some(hub_dir.join(sanitize_name(&p.name)).display().to_string())
                    } else {
                        None
                    };
                    json!({
                        "id": p.id,
                        "name": p.name,
                        "subscribed": subscribed,
                        "local_path": local_path,
                    })
                })
                .collect();
            json!({ "id": h.id, "name": h.name, "provider": h.provider.as_str(), "projects": projects })
        })
        .collect();
    json!({ "type": "projects", "loading": loading, "hubs": hubs_json })
}

/// `\\.\pipe\synka-ui-<SID>` for the current user.
pub fn pipe_name() -> anyhow::Result<String> {
    Ok(format!(
        r"\\.\pipe\synka-ui-{}",
        crate::cf::current_user_sid()?
    ))
}

/// Owned security descriptor from SDDL (freed on drop).
struct OwnedSd(PSECURITY_DESCRIPTOR);

// The descriptor is only read by CreateNamedPipe; it is not shared mutably.
unsafe impl Send for OwnedSd {}

impl Drop for OwnedSd {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0 .0)));
        }
    }
}

fn current_user_sd(sid: &str) -> anyhow::Result<OwnedSd> {
    let sddl: Vec<u16> = format!("D:P(A;;GA;;;{sid})")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut sd = PSECURITY_DESCRIPTOR(std::ptr::null_mut());
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )?;
    }
    Ok(OwnedSd(sd))
}

/// Pipe-name fragments Synka must never serve: Autodesk's own local endpoints, e.g. the
/// Desktop Connector service that Revit uses for linked models. Emulating them is not to
/// be implemented without written approval from Autodesk (DESIGN.md).
const FORBIDDEN_PIPE_FRAGMENTS: &[&str] = &["autodesk", "desktopconnector"];

fn check_pipe_name(name: &str) -> io::Result<()> {
    let lower = name.to_ascii_lowercase();
    if let Some(f) = FORBIDDEN_PIPE_FRAGMENTS.iter().find(|f| lower.contains(*f)) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to create pipe {name}: names containing '{f}' are reserved for Autodesk software"),
        ));
    }
    Ok(())
}

/// Creates one pipe instance with the given security descriptor (address kept as usize so the
/// serving future stays Send; the descriptor is alive for the whole serve loop).
fn create_instance(name: &str, sd: usize, first: bool) -> io::Result<NamedPipeServer> {
    check_pipe_name(name)?;
    let mut sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd as *mut c_void,
        bInheritHandle: false.into(),
    };
    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first);
    // Safety: `sa` lives for the call and points at the live descriptor owned by `serve`.
    unsafe {
        opts.create_with_security_attributes_raw(
            name,
            &mut sa as *mut SECURITY_ATTRIBUTES as *mut c_void,
        )
    }
}

/// Accept clients forever. Returns Err only when the pipe cannot be created (for example
/// another engine instance already serves it). The engine keeps running without the UI pipe.
pub async fn serve(hub: Arc<IpcHub>, cmds: UnboundedSender<TrayCmd>) -> anyhow::Result<()> {
    let sid = crate::cf::current_user_sid()?;
    let name = pipe_name()?;
    let sd = current_user_sd(&sid)?;
    let sd_addr = sd.0 .0 as usize;

    let mut server = create_instance(&name, sd_addr, true)?;
    tracing::info!("ipc: lyssnar på {name}");
    loop {
        let ready = server.connect().await.is_ok();
        // Create the next instance before handing this one to a client, so a new UI never
        // finds the pipe missing.
        let next = create_instance(&name, sd_addr, false)?;
        let current = std::mem::replace(&mut server, next);
        if ready {
            tokio::spawn(client(current, hub.clone(), cmds.clone()));
        }
    }
}

struct ClientGuard(Arc<IpcHub>);

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.0.clients.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn client<S>(pipe: S, hub: Arc<IpcHub>, cmds: UnboundedSender<TrayCmd>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    hub.clients.fetch_add(1, Ordering::Relaxed);
    let _guard = ClientGuard(hub.clone());
    let (rd, mut wr) = tokio::io::split(pipe);
    let mut rd = BufReader::new(rd);
    let mut events = hub.events.subscribe();
    let mut line: Vec<u8> = Vec::new();
    loop {
        tokio::select! {
            r = read_line(&mut rd, &mut line) => match r {
                Ok(0) => break,
                Ok(_) => {
                    let replies = handle_line(&line, &hub, &cmds);
                    line.clear();
                    if write_all_lines(&mut wr, &replies).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    tracing::warn!("ipc: {e}");
                    break;
                }
            },
            ev = events.recv() => match ev {
                Ok(l) => {
                    if wr.write_all(l.as_bytes()).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    // Too slow: the client missed events. Resend the full current state.
                    tracing::debug!("ipc: klient hann inte med ({n} händelser), skickar allt");
                    // Discard retained events older than the snapshot. Replaying them would
                    // overwrite the freshly restored UI state with stale status/activity.
                    // Subscribe first so events emitted while writing the snapshot survive.
                    events = hub.events.subscribe();
                    if write_all_lines(&mut wr, &hub.snapshot()).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }
}

/// Reads one `\n`-terminated line into `buf` (newline included). Ok(0) = the client closed the
/// pipe. Cancel-safe: partial input stays in `buf`. Lines over MAX_LINE are an error.
async fn read_line<R>(rd: &mut BufReader<R>, buf: &mut Vec<u8>) -> io::Result<usize>
where
    R: AsyncRead + Unpin,
{
    loop {
        if buf.last() == Some(&b'\n') {
            return Ok(buf.len());
        }
        if buf.len() > MAX_LINE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ipc: raden är för lång",
            ));
        }
        let room = (MAX_LINE + 1 - buf.len()) as u64;
        let n = (&mut *rd).take(room).read_until(b'\n', buf).await?;
        if n == 0 {
            return Ok(0);
        }
    }
}

async fn write_all_lines<W>(w: &mut W, lines: &[String]) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    for l in lines {
        w.write_all(l.as_bytes()).await?;
    }
    w.flush().await
}

/// Parses one command line and returns the lines to send back (ack first, then any snapshot).
fn handle_line(line: &[u8], hub: &IpcHub, cmds: &UnboundedSender<TrayCmd>) -> Vec<String> {
    let text = line.trim_ascii();
    if text.is_empty() {
        return Vec::new();
    }
    let value: Value = match serde_json::from_slice(text) {
        Ok(v) => v,
        Err(e) => {
            return ack(None, Err(format!("ogiltig JSON: {e}")))
                .into_iter()
                .collect()
        }
    };
    let id = value.get("id").and_then(Value::as_i64);
    let cmd: Command = match serde_json::from_value(value) {
        Ok(c) => c,
        Err(e) => {
            return ack(id, Err(format!("okänt eller ogiltigt kommando: {e}")))
                .into_iter()
                .collect()
        }
    };
    match dispatch(cmd, hub, cmds) {
        Ok(extra) => {
            let mut out: Vec<String> = ack(id, Ok(())).into_iter().collect();
            out.extend(extra);
            out
        }
        Err(e) => ack(id, Err(e)).into_iter().collect(),
    }
}

/// `{"type":"ack",...}` line. Successes without an id are silent (nothing to correlate).
fn ack(id: Option<i64>, res: Result<(), String>) -> Option<String> {
    let mut v = match &res {
        Ok(()) if id.is_none() => return None,
        Ok(()) => json!({ "type": "ack", "ok": true }),
        Err(e) => json!({ "type": "ack", "ok": false, "error": e }),
    };
    if let Some(id) = id {
        v["id"] = json!(id);
    }
    let mut s = v.to_string();
    s.push('\n');
    Some(s)
}

/// The provider named in a command. Unknown names are refused with a fixed text.
fn parse_provider(name: &str) -> Result<Provider, String> {
    Provider::parse(name)
        .ok_or_else(|| "Okänd leverantör. Använd acc, streambim eller interaxo.".to_string())
}

/// The StreamBIM sign-in fields. The server is exactly one of `region` (a subdomain such as "app")
/// or `url` (a custom https address); the username and the password are required. The server is
/// checked here the same way the engine checks it again.
fn streambim_login(
    region: Option<String>,
    url: Option<String>,
    username: Option<String>,
    password: Option<Secret>,
) -> Result<StreamBimLogin, String> {
    let server = match (region, url) {
        (Some(region), None) => {
            server_from_region(&region)?;
            StreamBimServer::Region(region)
        }
        (None, Some(url)) => {
            server_from_url(&url)?;
            StreamBimServer::Url(url)
        }
        (Some(_), Some(_)) => {
            return Err("Ange antingen region eller adress för StreamBIM, inte båda.".into())
        }
        (None, None) => return Err("Ange region eller adress för StreamBIM.".into()),
    };
    let username = username.unwrap_or_default().trim().to_string();
    if username.is_empty() {
        return Err("Ange e-postadress för StreamBIM.".into());
    }
    match password {
        Some(password) if !password.0.is_empty() => Ok(StreamBimLogin {
            server,
            username,
            password,
        }),
        _ => Err("Ange lösenordet för StreamBIM.".into()),
    }
}

/// The StreamBIM account a command names, when it names one: a valid account key, and only with
/// the StreamBIM provider (ACC and Interaxo have one account each, so `account` is refused there).
fn account_arg(
    provider: Option<Provider>,
    account: Option<String>,
) -> Result<Option<String>, String> {
    let Some(account) = account else {
        return Ok(None);
    };
    if provider != Some(Provider::StreamBim) {
        return Err("Kontot (account) gäller bara StreamBIM.".into());
    }
    if !valid_key(&account) {
        return Err("Ogiltigt StreamBIM-konto.".into());
    }
    Ok(Some(account))
}

/// Correlation IDs are public UUIDs generated by the UI, never arbitrary log/error text.
fn check_validation_request_id(id: &str) -> Result<(), String> {
    if id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        Ok(())
    } else {
        Err("request_id måste vara ett UUID.".into())
    }
}

/// Executes one command. Ok(extra lines) for commands answered here (`hello`).
fn dispatch(
    cmd: Command,
    hub: &IpcHub,
    cmds: &UnboundedSender<TrayCmd>,
) -> Result<Vec<String>, String> {
    let tray = match cmd {
        Command::Hello { version } => {
            tracing::info!("ipc: hello från UI {}", version.unwrap_or_default());
            cmds.send(TrayCmd::Hello)
                .map_err(|_| "motorn kör inte".to_string())?;
            return Ok(hub.snapshot());
        }
        Command::SignIn {
            provider,
            region,
            url,
            username,
            password,
        } => {
            let provider = parse_provider(provider.as_deref().unwrap_or("acc"))?;
            if !hub.offers(provider) {
                return Err(config::off_text(provider).into());
            }
            let streambim = match provider {
                Provider::StreamBim => Some(streambim_login(region, url, username, password)?),
                _ => None,
            };
            TrayCmd::SignIn {
                provider,
                streambim,
            }
        }
        Command::SignInMfa {
            provider,
            account,
            code,
        } => {
            let provider = parse_provider(&provider)?;
            if provider != Provider::StreamBim {
                return Err("Engångskod används bara för StreamBIM.".into());
            }
            if !hub.offers(provider) {
                return Err(config::off_text(provider).into());
            }
            let account = account
                .filter(|account| !account.is_empty())
                .ok_or_else(|| "Ange vilket StreamBIM-konto koden gäller.".to_string())?;
            if !valid_key(&account) {
                return Err("Ogiltigt StreamBIM-konto.".into());
            }
            if code.0.len() != 6 || !code.0.bytes().all(|b| b.is_ascii_digit()) {
                return Err("Koden ska vara 6 siffror.".into());
            }
            TrayCmd::SignInMfa {
                provider,
                account,
                code,
            }
        }
        Command::CancelSignIn { provider, account } => {
            let provider = parse_provider(&provider)?;
            TrayCmd::CancelSignIn {
                provider,
                account: account_arg(Some(provider), account)?,
            }
        }
        Command::SignOut { provider, account } => {
            let provider = provider.as_deref().map(parse_provider).transpose()?;
            TrayCmd::SignOut {
                provider,
                account: account_arg(provider, account)?,
            }
        }
        Command::StreamBimRegions if !hub.offers(Provider::StreamBim) => {
            return Err(config::STREAMBIM_OFF_TEXT.into());
        }
        Command::StreamBimRegions => TrayCmd::StreamBimRegions,
        Command::TestApsClientId {
            client_id,
            request_id,
        } => {
            check_validation_request_id(&request_id)?;
            config::check_setting("aps_client_id", &json!(client_id))?;
            let client_id = client_id.trim().to_string();
            if client_id.is_empty() {
                return Err("Ange aps_client_id att testa, eller återställ standardvärdet.".into());
            }
            TrayCmd::TestApsClientId {
                client_id,
                request_id,
            }
        }
        Command::CancelApsClientIdTest { request_id } => {
            check_validation_request_id(&request_id)?;
            TrayCmd::CancelApsClientIdTest { request_id }
        }
        Command::SyncNow => TrayCmd::SyncNow,
        Command::OpenFolder { path: None } => TrayCmd::OpenFolder,
        Command::OpenFolder { path: Some(p) } => {
            let path = PathBuf::from(&p);
            if !path.is_absolute() {
                return Err("sökvägen måste vara absolut".into());
            }
            TrayCmd::OpenPath(path)
        }
        Command::OpenLog => TrayCmd::OpenLog,
        Command::RefreshProjects => TrayCmd::RefreshProjects,
        Command::SetProject {
            hub_id,
            project_id,
            subscribe,
        } => TrayCmd::SetProject {
            hub_id,
            project_id,
            subscribe,
        },
        Command::SetSetting { key, value } => {
            if key.starts_with("interaxo_") && !hub.interaxo_enabled {
                return Err(config::INTERAXO_OFF_TEXT.into());
            }
            config::check_setting(&key, &value)?;
            if key == "aps_client_id" && value.as_str().is_some_and(|id| !id.trim().is_empty()) {
                return Err("aps_client_id måste testas innan det sparas. Använd Testa och spara i en uppdaterad Synka.".into());
            }
            TrayCmd::SetSetting { key, value }
        }
        Command::FreeUpSpace { project_id } => TrayCmd::FreeUpSpace { project_id },
        Command::CheckUpdates => TrayCmd::CheckUpdates,
        Command::InstallUpdate => TrayCmd::InstallUpdate,
        Command::RetryFailed => TrayCmd::RetryFailed,
        Command::RetryJob { job_id } => TrayCmd::RetryJob { job_id },
        Command::ClearActivity => {
            hub.clear_activity();
            return Ok(Vec::new());
        }
        Command::ExportDiagnostics => TrayCmd::ExportDiagnostics,
        Command::Reset { project_id, path } => {
            let path = path.map(PathBuf::from);
            if path.as_ref().is_some_and(|p| !p.is_absolute()) {
                return Err("sökvägen måste vara absolut".into());
            }
            if project_id.is_none() && path.is_none() {
                return Err("reset behöver project_id eller path".into());
            }
            TrayCmd::Reset { project_id, path }
        }
        Command::ConfirmDeletes {
            project_id,
            confirm,
        } => TrayCmd::ConfirmDeletes {
            project_id,
            confirm,
        },
        Command::ResetAll => TrayCmd::ResetAll,
        Command::MoveSyncRoot { path } => {
            let path = PathBuf::from(path.trim());
            // Answered at once so the window can show why; the engine checks again.
            crate::sync::check_new_root(&hub.sync_root, &path)?;
            TrayCmd::MoveSyncRoot { path }
        }
        Command::QuitEngine => TrayCmd::Quit,
    };
    cmds.send(tray).map_err(|_| "motorn kör inte".to_string())?;
    Ok(Vec::new())
}

#[cfg(test)]
mod resilience_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{FailedItem, Severity, Transfer};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ClientOptions;

    fn parse(s: &str) -> Command {
        serde_json::from_str(s).unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    #[test]
    fn parses_every_command_from_the_contract() {
        assert_eq!(
            parse(r#"{"cmd":"hello","version":"0.2.0"}"#),
            Command::Hello {
                version: Some("0.2.0".into())
            }
        );
        assert_eq!(
            parse(r#"{"cmd":"sign_in"}"#),
            Command::SignIn {
                provider: None,
                region: None,
                url: None,
                username: None,
                password: None,
            }
        );
        assert_eq!(
            parse(r#"{"cmd":"sign_out","id":2}"#),
            Command::SignOut {
                provider: None,
                account: None,
            }
        );
        assert_eq!(parse(r#"{"cmd":"sync_now"}"#), Command::SyncNow);
        assert_eq!(
            parse(r#"{"cmd":"open_folder"}"#),
            Command::OpenFolder { path: None }
        );
        assert_eq!(
            parse(r#"{"cmd":"open_folder","path":"C:\\Synka\\x"}"#),
            Command::OpenFolder {
                path: Some("C:\\Synka\\x".into())
            }
        );
        assert_eq!(parse(r#"{"cmd":"open_log"}"#), Command::OpenLog);
        assert_eq!(
            parse(r#"{"cmd":"refresh_projects"}"#),
            Command::RefreshProjects
        );
        assert_eq!(
            parse(r#"{"cmd":"set_project","hub_id":"b.h1","project_id":"b.p1","subscribe":true}"#),
            Command::SetProject {
                hub_id: "b.h1".into(),
                project_id: "b.p1".into(),
                subscribe: true
            }
        );
        assert_eq!(
            parse(r#"{"cmd":"set_setting","key":"max_downloads","value":4}"#),
            Command::SetSetting {
                key: "max_downloads".into(),
                value: json!(4)
            }
        );
        assert_eq!(
            parse(r#"{"cmd":"set_setting","key":"log_level","value":"debug"}"#),
            Command::SetSetting {
                key: "log_level".into(),
                value: json!("debug")
            }
        );
        assert_eq!(
            parse(r#"{"cmd":"free_up_space"}"#),
            Command::FreeUpSpace { project_id: None }
        );
        assert_eq!(
            parse(r#"{"cmd":"free_up_space","project_id":"b.p1"}"#),
            Command::FreeUpSpace {
                project_id: Some("b.p1".into())
            }
        );
        assert_eq!(parse(r#"{"cmd":"check_updates"}"#), Command::CheckUpdates);
        assert_eq!(parse(r#"{"cmd":"install_update"}"#), Command::InstallUpdate);
        assert_eq!(parse(r#"{"cmd":"reset_all"}"#), Command::ResetAll);
        assert_eq!(
            parse(r#"{"cmd":"move_sync_root","path":"D:\\Projekt\\Synka"}"#),
            Command::MoveSyncRoot {
                path: "D:\\Projekt\\Synka".into()
            }
        );
        assert_eq!(parse(r#"{"cmd":"retry_failed"}"#), Command::RetryFailed);
        assert_eq!(
            parse(r#"{"cmd":"retry_job","job_id":42}"#),
            Command::RetryJob { job_id: 42 }
        );
        assert_eq!(parse(r#"{"cmd":"clear_activity"}"#), Command::ClearActivity);
        assert_eq!(
            parse(r#"{"cmd":"export_diagnostics"}"#),
            Command::ExportDiagnostics
        );
        assert_eq!(
            parse(r#"{"cmd":"reset","project_id":"b.p1"}"#),
            Command::Reset {
                project_id: Some("b.p1".into()),
                path: None
            }
        );
        assert_eq!(
            parse(r#"{"cmd":"confirm_deletes","project_id":"b.p1","confirm":false}"#),
            Command::ConfirmDeletes {
                project_id: "b.p1".into(),
                confirm: false
            }
        );
        assert_eq!(parse(r#"{"cmd":"quit_engine"}"#), Command::QuitEngine);
    }

    #[test]
    fn command_round_trip() {
        for s in [
            r#"{"cmd":"set_project","hub_id":"b.h1","project_id":"b.p1","subscribe":false}"#,
            r#"{"cmd":"set_setting","key":"poll_active_secs","value":60}"#,
            r#"{"cmd":"set_setting","key":"start_at_login","value":true}"#,
        ] {
            let c = parse(s);
            let back: Command = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
            assert_eq!(c, back);
        }
    }

    #[test]
    fn unknown_or_broken_commands_are_rejected() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), true);
        let r = handle_line(br#"{"cmd":"nope","id":7}"#, &hub, &tx);
        assert_eq!(r.len(), 1);
        let v: Value = serde_json::from_str(&r[0]).unwrap();
        assert_eq!(v["type"], "ack");
        assert_eq!(v["id"], 7);
        assert_eq!(v["ok"], false);

        let r = handle_line(
            br#"{"cmd":"set_setting","id":8,"key":"max_uploads","value":9}"#,
            &hub,
            &tx,
        );
        let v: Value = serde_json::from_str(&r[0]).unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["id"], 8);

        let r = handle_line(
            br#"{"cmd":"open_folder","id":9,"path":"relativ"}"#,
            &hub,
            &tx,
        );
        let v: Value = serde_json::from_str(&r[0]).unwrap();
        assert_eq!(v["ok"], false);

        // A move into the current root is refused in the ack, with the reason.
        let r = handle_line(
            br#"{"cmd":"move_sync_root","id":10,"path":"C:\\Synka\\Ny"}"#,
            &hub,
            &tx,
        );
        let v: Value = serde_json::from_str(&r[0]).unwrap();
        assert_eq!(
            (v["ok"].clone(), v["id"].clone()),
            (json!(false), json!(10))
        );
        assert!(
            v["error"]
                .as_str()
                .unwrap()
                .contains("nuvarande synkmappen"),
            "{v}"
        );
    }

    #[test]
    fn client_id_override_commands_are_validated_before_reaching_the_engine() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), true);
        for value in [json!(""), json!(" \t\r\n")] {
            let line = json!({
                "cmd": "set_setting", "id": 21, "key": "aps_client_id", "value": value
            })
            .to_string();
            let replies = handle_line(line.as_bytes(), &hub, &tx);
            assert_eq!(
                serde_json::from_str::<Value>(&replies[0]).unwrap(),
                json!({"type": "ack", "ok": true, "id": 21})
            );
            assert!(matches!(
                rx.try_recv(),
                Ok(TrayCmd::SetSetting { key, value: forwarded })
                    if key == "aps_client_id" && forwarded == value
            ));
        }

        for value in [
            Value::Null,
            json!(false),
            json!("valid-but-untested-client"),
            json!("https://aps.autodesk.com/app/test"),
            json!("client id"),
            json!("client\tid"),
            json!("client\u{0000}id"),
            json!("x".repeat(257)),
        ] {
            let line = json!({
                "cmd": "set_setting", "id": 22, "key": "aps_client_id", "value": value
            })
            .to_string();
            let replies = handle_line(line.as_bytes(), &hub, &tx);
            let reply: Value = serde_json::from_str(&replies[0]).unwrap();
            assert_eq!(reply["type"], "ack");
            assert_eq!(reply["id"], 22);
            assert_eq!(reply["ok"], false, "accepted {value}");
            assert!(reply["error"].as_str().unwrap().contains("aps_client_id"));
            assert!(rx.try_recv().is_err(), "forwarded {value}");
        }
    }

    #[test]
    fn client_validation_commands_require_valid_ids_and_preserve_correlation() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), true);
        let request_id = "82e8eba6-50d1-4be0-a81f-c84f32777725";
        for command in ["test_aps_client_id", "cancel_aps_client_id_test"] {
            let line = json!({"cmd": command, "id": 31, "client_id": " test-client ", "request_id": request_id}).to_string();
            let replies = handle_line(line.as_bytes(), &hub, &tx);
            assert_eq!(
                serde_json::from_str::<Value>(&replies[0]).unwrap()["ok"],
                true
            );
            match rx.try_recv().unwrap() {
                TrayCmd::TestApsClientId {
                    client_id,
                    request_id: id,
                } => {
                    assert_eq!(client_id, "test-client");
                    assert_eq!(id, request_id);
                }
                TrayCmd::CancelApsClientIdTest { request_id: id } => assert_eq!(id, request_id),
                other => panic!("wrong forwarded command: {other:?}"),
            }
            for invalid in [
                "",
                "not-a-uuid",
                "x".repeat(1000).as_str(),
                "82e8eba6-50d1-4be0-a81f-c84f3277772!",
            ] {
                let line = json!({"cmd": command, "id": 32, "client_id": "test-client", "request_id": invalid}).to_string();
                let replies = handle_line(line.as_bytes(), &hub, &tx);
                assert_eq!(
                    serde_json::from_str::<Value>(&replies[0]).unwrap()["ok"],
                    false
                );
                assert!(rx.try_recv().is_err());
            }
        }
        for invalid_client in [
            "",
            " ",
            "bad client",
            "https://example.invalid",
            "x".repeat(257).as_str(),
        ] {
            let line = json!({"cmd": "test_aps_client_id", "id": 33, "client_id": invalid_client, "request_id": request_id}).to_string();
            let replies = handle_line(line.as_bytes(), &hub, &tx);
            assert_eq!(
                serde_json::from_str::<Value>(&replies[0]).unwrap()["ok"],
                false
            );
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn client_validation_outcome_replays_after_reconnect_without_credentials() {
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), true);
        let request_id = "82e8eba6-50d1-4be0-a81f-c84f32777725";
        for state in ["testing", "saved", "failed", "cancelled"] {
            let mut live = hub.events.subscribe();
            let error = (state == "failed").then(|| "HTTP 401: invalid_client".into());
            hub.on_msg(&UiMsg::ApsClientIdValidation {
                request_id: request_id.into(),
                state,
                error: error.clone(),
            });
            let event: Value = serde_json::from_str(&live.try_recv().unwrap()).unwrap();
            drop(live);
            let replay = hub
                .snapshot()
                .into_iter()
                .map(|line| serde_json::from_str::<Value>(&line).unwrap())
                .find(|v| v["type"] == "aps_client_id_validation")
                .unwrap();
            assert_eq!(replay, event);
            assert_eq!(
                replay,
                json!({"type": "aps_client_id_validation", "request_id": request_id, "state": state, "error": error})
            );
        }
        assert_eq!(
            hub.snapshot()
                .iter()
                .filter(|line| line.contains("aps_client_id_validation"))
                .count(),
            1
        );
    }

    #[test]
    fn client_validation_cancel_replays_only_terminal_results() {
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), true);
        let mut events = hub.events.subscribe();
        let request_id = "82e8eba6-50d1-4be0-a81f-c84f32777725";
        assert!(!hub.replay_client_validation_result(request_id));
        hub.on_msg(&UiMsg::ApsClientIdValidation {
            request_id: request_id.into(),
            state: "testing",
            error: None,
        });
        events.try_recv().unwrap();
        assert!(!hub.replay_client_validation_result(request_id));
        assert!(events.try_recv().is_err());
        for state in ["saved", "failed", "cancelled"] {
            hub.on_msg(&UiMsg::ApsClientIdValidation {
                request_id: request_id.into(),
                state,
                error: None,
            });
            let original = events.try_recv().unwrap();
            assert!(hub.replay_client_validation_result(request_id));
            assert_eq!(events.try_recv().unwrap(), original);
        }
    }

    #[test]
    fn client_validation_replay_keeps_recent_windows_and_has_a_fixed_bound() {
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), true);
        for operation in 0..17 {
            hub.on_msg(&UiMsg::ApsClientIdValidation {
                request_id: format!("82e8eba6-50d1-4be0-a81f-{operation:012x}"),
                state: "cancelled",
                error: None,
            });
        }
        let events = hub
            .snapshot()
            .into_iter()
            .map(|line| serde_json::from_str::<Value>(&line).unwrap())
            .filter(|event| event["type"] == "aps_client_id_validation")
            .collect::<Vec<_>>();
        assert_eq!(events.len(), CLIENT_VALIDATION_CAP);
        assert_eq!(
            events.first().unwrap()["request_id"],
            "82e8eba6-50d1-4be0-a81f-000000000001"
        );
        assert_eq!(
            events.last().unwrap()["request_id"],
            "82e8eba6-50d1-4be0-a81f-000000000010"
        );
        assert!(events.iter().all(|event| event["state"] == "cancelled"));
    }

    #[test]
    fn a_pending_sign_in_wait_is_replayed_to_a_new_window_until_it_ends() {
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), true);
        let (cmds, _rx) = tokio::sync::mpsc::unbounded_channel();
        let hello = |hub: &IpcHub| -> Vec<Value> {
            handle_line(br#"{"cmd":"hello"}"#, hub, &cmds)
                .iter()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect()
        };
        let sign_in = |hub: &IpcHub,
                       provider: Provider,
                       account: Option<&str>,
                       state: &'static str,
                       error: Option<&str>| {
            hub.on_msg(&UiMsg::SignInProgress {
                provider,
                account: account.map(str::to_string),
                state,
                error: error.map(str::to_string),
            });
        };
        let pending = |lines: &[Value]| -> Vec<Value> {
            lines
                .iter()
                .filter(|v| v["type"] == "sign_in_progress")
                .cloned()
                .collect()
        };
        hub.on_msg(&UiMsg::Status(Status {
            text: "Logga in".into(),
            state: "signed_out",
            sync_root: r"C:\Synka".into(),
            engine_version: "test".into(),
            ..Default::default()
        }));
        sign_in(
            &hub,
            Provider::StreamBim,
            Some("japan"),
            "mfa_required",
            None,
        );
        let reply = hello(&hub);
        assert_eq!(reply[0]["type"], "status", "the replay follows status");
        assert_eq!(
            pending(&reply),
            vec![json!({
                "type": "sign_in_progress",
                "provider": "streambim",
                "account": "japan",
                "state": "mfa_required",
                "error": null
            })]
        );
        assert_eq!(reply[1]["type"], "sign_in_progress");

        // Two accounts waiting at once, and ACC: one entry each, in provider order, then account.
        sign_in(&hub, Provider::StreamBim, Some("app"), "mfa_required", None);
        sign_in(&hub, Provider::Acc, None, "browser", None);
        let waits: Vec<(String, Option<String>, String)> = pending(&hello(&hub))
            .iter()
            .map(|v| {
                (
                    v["provider"].as_str().unwrap().into(),
                    v["account"].as_str().map(str::to_string),
                    v["state"].as_str().unwrap().into(),
                )
            })
            .collect();
        assert_eq!(
            waits,
            vec![
                ("acc".into(), None, "browser".into()),
                (
                    "streambim".into(),
                    Some("app".into()),
                    "mfa_required".into()
                ),
                (
                    "streambim".into(),
                    Some("japan".into()),
                    "mfa_required".into()
                ),
            ]
        );

        // A terminal state ends one account's wait only.
        sign_in(
            &hub,
            Provider::StreamBim,
            Some("japan"),
            "cancelled",
            Some("Tiden för koden gick ut – logga in igen."),
        );
        assert_eq!(pending(&hello(&hub)).len(), 2);
        sign_in(&hub, Provider::Acc, None, "signed_in", None);
        assert_eq!(pending(&hello(&hub)).len(), 1);
        sign_in(
            &hub,
            Provider::StreamBim,
            Some("app"),
            "failed",
            Some("HTTP 401"),
        );
        assert!(pending(&hello(&hub)).is_empty());

        sign_in(&hub, Provider::Interaxo, None, "browser", None);
        sign_in(&hub, Provider::Interaxo, None, "failed", Some("HTTP 401"));
        assert!(pending(&hello(&hub)).is_empty());
    }

    #[test]
    fn a_checked_move_reaches_the_engine() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let base = std::env::temp_dir().join(format!("synka-ipc-move-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let hub = IpcHub::new(base.join("Synka"), true);
        let to = base.join("Ny plats").join("Synka");
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        let line =
            json!({"cmd": "move_sync_root", "id": 11, "path": to.to_string_lossy()}).to_string();
        let r = handle_line(line.as_bytes(), &hub, &tx);
        let v: Value = serde_json::from_str(&r[0]).unwrap();
        // Wine and some CI disks are not NTFS: then the reason names the drive, not the path.
        match v["ok"].as_bool() {
            Some(true) => {
                assert!(matches!(rx.try_recv(), Ok(TrayCmd::MoveSyncRoot { path }) if path == to))
            }
            _ => assert!(v["error"].as_str().unwrap().contains("disk"), "{v}"),
        }
        assert!(handle_line(br#"{"cmd":"reset_all","id":12}"#, &hub, &tx).len() == 1);
        assert!(matches!(rx.try_recv(), Ok(TrayCmd::ResetAll)));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn commands_reach_the_engine_and_are_acked() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), true);
        let r = handle_line(br#"{"cmd":"sync_now","id":3}"#, &hub, &tx);
        assert_eq!(r.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&r[0]).unwrap(),
            json!({"type":"ack","ok":true,"id":3})
        );
        assert!(matches!(rx.try_recv(), Ok(TrayCmd::SyncNow)));

        // hello is answered here; the engine only hears that a window connected.
        let r = handle_line(br#"{"cmd":"hello","id":4,"version":"x"}"#, &hub, &tx);
        assert!(matches!(rx.try_recv(), Ok(TrayCmd::Hello)));
        assert!(rx.try_recv().is_err());
        assert_eq!(
            serde_json::from_str::<Value>(&r[0]).unwrap(),
            json!({"type":"ack","ok":true,"id":4})
        );
        assert!(r.len() >= 3, "ack + projects + activity");
    }

    #[test]
    fn status_event_shape() {
        let s = Status {
            user: Some(crate::auth::UserInfo {
                user_id: "u".into(),
                name: "Anna".into(),
                email: "a@x.se".into(),
            }),
            text: "Synkar…".into(),
            state: "syncing",
            error: None,
            pending_jobs: 2,
            failed_jobs: 1,
            transfers: vec![Transfer {
                name: "plan.rvt".into(),
                project: "Projekt 1".into(),
                direction: "down",
                done: 10,
                total: 100,
            }],
            sync_root: r"C:\Synka".into(),
            held_deletes: vec![],
            failed: vec![FailedItem {
                job_id: 7,
                project_id: "p1".into(),
                project: "Projekt 1".into(),
                name: "a.xlsm".into(),
                path: Some(r"C:\Synka\a.xlsm".into()),
                folder: false,
                kind: "upload".into(),
                error: "fel".into(),
                count: 3,
            }],
            offline_projects: vec!["Publika".into()],
            checking: false,
            next_check_ms: Some(1_700_000_900_000),
            last_check_ms: Some(1_700_000_000_000),
            local_bytes: None,
            engine_version: "0.1.0".into(),
            accounts: vec![AccountStatus {
                provider: Provider::Acc,
                account: None,
                label: "ACC",
                configured: true,
                signed_in: true,
                signing_in: false,
                user: Some(crate::auth::UserInfo {
                    user_id: "u".into(),
                    name: "Anna".into(),
                    email: "a@x.se".into(),
                }),
                host: None,
            }],
            queue: vec![crate::app::QueueEntry {
                project: "Nobel Center".into(),
                provider: "streambim",
                hub_id: "streambim:app".into(),
                hub: "StreamBIM".into(),
                state: "applying",
                next_ms: 1_700_000_030_000,
                pace_secs: 30,
                active_until_ms: Some(1_700_000_600_000),
                changes: Some(3),
                last_ms: None,
            }],
        };
        let v = status_json(&s);
        assert_eq!(
            v["queue"],
            json!([{
                "project": "Nobel Center",
                "provider": "streambim",
                "hub_id": "streambim:app",
                "hub": "StreamBIM",
                "state": "applying",
                "next_ms": 1_700_000_030_000i64,
                "pace_secs": 30,
                "active_until_ms": 1_700_000_600_000i64,
                "changes": 3,
                "last_ms": null,
            }])
        );
        assert_eq!(v["type"], "status");
        assert_eq!(v["signed_in"], true);
        assert_eq!(v["accounts"][0]["provider"], "acc");
        assert_eq!(v["accounts"][0]["signed_in"], true);
        assert!(
            !v.to_string().contains("\"u\""),
            "user ids never reach the UI"
        );
        assert_eq!(v["user"], json!({"name":"Anna","email":"a@x.se"}));
        assert_eq!(v["state"], "syncing");
        assert!(v["error"].is_null());
        assert_eq!(v["pending_jobs"], 2);
        assert_eq!(v["failed_jobs"], 1);
        assert_eq!(
            v["transfers"][0],
            json!({"name":"plan.rvt","project":"Projekt 1","direction":"down","done":10,"total":100})
        );
        assert!(v["local_bytes"].is_null());
        assert_eq!(v["engine_version"], "0.1.0");
        assert!(v["user"].get("user_id").is_none());
        assert_eq!(v["failed"][0]["job_id"], 7);
        assert_eq!(v["failed"][0]["folder"], false);
        assert_eq!(v["offline_projects"], json!(["Publika"]));
        assert_eq!(v["checking"], json!(false));
        assert_eq!(v["next_check_ms"], json!(1_700_000_900_000i64));
        assert_eq!(v["last_check_ms"], json!(1_700_000_000_000i64));
    }

    #[test]
    fn projects_event_shape_and_local_path() {
        let hub = HubInfo {
            id: "b.h1".into(),
            name: "Byggfirma: Syd".into(),
            region: None,
            provider: crate::model::Provider::Acc,
        };
        let p1 = ProjectInfo {
            id: "b.p1".into(),
            hub_id: "b.h1".into(),
            name: "Kv 5".into(),
            root_folder_urn: None,
            scopes: vec![],
            provider: crate::model::Provider::Acc,
            meta: None,
        };
        let p2 = ProjectInfo {
            id: "b.p2".into(),
            hub_id: "b.h1".into(),
            name: "Aa".into(),
            root_folder_urn: None,
            scopes: vec![],
            provider: crate::model::Provider::Acc,
            meta: None,
        };
        let hubs: HubList = vec![(hub, vec![(p1, true), (p2, false)])];
        let v = projects_json(&hubs, false, Path::new(r"C:\Synka"));
        assert_eq!(v["type"], "projects");
        assert_eq!(v["loading"], false);
        let h = &v["hubs"][0];
        assert_eq!(h["id"], "b.h1");
        // projects sorted by name: "Aa" (not subscribed) first
        assert_eq!(h["projects"][0]["name"], "Aa");
        assert_eq!(h["projects"][0]["subscribed"], false);
        assert!(h["projects"][0]["local_path"].is_null());
        assert_eq!(h["projects"][1]["subscribed"], true);
        assert_eq!(
            h["projects"][1]["local_path"],
            r"C:\Synka\Byggfirma_ Syd\Kv 5"
        );
    }

    #[test]
    fn notify_update_settings_and_activity_shapes() {
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), true);
        let mut rx = hub.events.subscribe();

        hub.on_msg(&UiMsg::notify(Severity::Warning, "Kan inte avsluta"));
        let v: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(
            v,
            json!({"type":"notify","title":"Synka","body":"Kan inte avsluta","severity":"warning"})
        );

        hub.on_msg(&UiMsg::Update {
            available: true,
            version: Some("0.3.0".into()),
            error: None,
            installing: false,
        });
        let v: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(
            v,
            json!({"type":"update","available":true,"version":"0.3.0","error":null,"installing":false})
        );

        hub.on_msg(&UiMsg::Settings(SettingsView {
            propagate_deletes: true,
            max_downloads: 4,
            max_uploads: 2,
            poll_active_secs: 30,
            log_level: "info".into(),
            start_at_login: false,
            auto_update: true,
            update_channel_configured: false,
            sync_root: r"C:\Synka".into(),
            client_id_configured: false,
            aps_client_id: None,
            aps_client_id_override_supported: true,
            aps_client_id_validation_supported: true,
            providers: vec!["acc", "streambim", "interaxo"],
            build_providers: vec!["acc", "streambim", "interaxo"],
            interaxo_client_id: None,
            interaxo_redirect_uri: "http://localhost:47864/".into(),
            interaxo_redirect_uri_default: "http://localhost:47864/",
            interaxo_client_secret_set: false,
        }));
        let v: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(v["type"], "settings");
        assert_eq!(v["max_downloads"], 4);
        assert_eq!(v["client_id_configured"], false);
        assert!(v["aps_client_id"].is_null());
        assert_eq!(v["aps_client_id_override_supported"], true);

        for i in 0..205 {
            hub.on_msg(&UiMsg::Activity(ActivityItem {
                ts_ms: i,
                kind: "download",
                name: format!("f{i}"),
                project: "P".into(),
                detail: String::new(),
                path: if i == 0 { r"C:\Synka0".into() } else { String::new() },
            }));
        }
        let v: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(v["type"], "activity_item");
        assert_eq!(v["item"]["name"], "f0");
        assert_eq!(v["item"]["path"], r"C:\Synka0", "the place on disk, when known");
        let v: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert!(v["item"].get("path").is_none(), "left out when there is none");
        // The ring keeps the newest 200, newest first.
        let snap = hub.snapshot();
        let act: Value = serde_json::from_str(snap.last().unwrap()).unwrap();
        assert_eq!(act["type"], "activity");
        assert_eq!(act["items"].as_array().unwrap().len(), 200);
        assert_eq!(act["items"][0]["name"], "f204");
        assert_eq!(act["items"][199]["name"], "f5");
    }

    #[test]
    fn settings_snapshot_exposes_only_the_normalized_saved_client_id_override() {
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), true);
        let mut rx = hub.events.subscribe();
        let mut config = config::Config::default();
        for input in [None, Some(" \ttest-client_ID_123\r\n"), Some(" \t\r\n")] {
            config.aps_client_id = input.map(str::to_string);
            hub.on_msg(&UiMsg::Settings(SettingsView {
                propagate_deletes: config.propagate_deletes,
                max_downloads: config.max_downloads,
                max_uploads: config.max_uploads,
                poll_active_secs: config.poll_active_secs,
                log_level: config.log_level.clone(),
                start_at_login: false,
                auto_update: config.auto_update,
                update_channel_configured: config.update_source().is_some(),
                sync_root: r"C:\Synka".into(),
                client_id_configured: config.client_id_configured(),
                aps_client_id: config.explicit_client_id_override().map(str::to_string),
                aps_client_id_override_supported: true,
                aps_client_id_validation_supported: true,
                providers: vec!["acc", "streambim", "interaxo"],
                build_providers: vec!["acc", "streambim", "interaxo"],
                interaxo_client_id: None,
                interaxo_redirect_uri: "http://localhost:47864/".into(),
                interaxo_redirect_uri_default: "http://localhost:47864/",
                interaxo_client_secret_set: false,
            }));
            let event: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
            assert_eq!(event["aps_client_id_override_supported"], true);
            assert_eq!(event["client_id_configured"], true);
            if input.is_some_and(|id| !id.trim().is_empty()) {
                assert_eq!(event["aps_client_id"], "test-client_ID_123");
            } else {
                assert!(event["aps_client_id"].is_null());
            }
            let cached = hub
                .snapshot()
                .into_iter()
                .map(|line| serde_json::from_str::<Value>(&line).unwrap())
                .find(|value| value["type"] == "settings")
                .unwrap();
            assert_eq!(cached, event);
        }
    }

    #[test]
    fn sign_in_commands_parse_with_defaults_and_validate_each_field() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), true);

        // ACC needs no fields.
        let r = handle_line(br#"{"cmd":"sign_in","id":1}"#, &hub, &tx);
        assert_eq!(
            serde_json::from_str::<Value>(&r[0]).unwrap(),
            json!({"type":"ack","ok":true,"id":1})
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayCmd::SignIn {
                provider: Provider::Acc,
                streambim: None
            })
        ));

        // StreamBIM with everything it needs; the username is trimmed.
        let r = handle_line(
            br#"{"cmd":"sign_in","id":2,"provider":"streambim","region":"app","username":" anna@example.se ","password":"pw-one"}"#,
            &hub,
            &tx,
        );
        assert_eq!(
            serde_json::from_str::<Value>(&r[0]).unwrap()["ok"],
            json!(true)
        );
        match rx.try_recv() {
            Ok(TrayCmd::SignIn {
                provider: Provider::StreamBim,
                streambim: Some(login),
            }) => {
                assert_eq!(login.server, StreamBimServer::Region("app".into()));
                assert_eq!(login.username, "anna@example.se");
                assert_eq!(login.password.0, "pw-one");
            }
            other => panic!("{other:?}"),
        }

        // Each missing or invalid StreamBIM field, and an unknown provider, is refused in the ack.
        for line in [
            r#"{"cmd":"sign_in","id":3,"provider":"streambim","username":"a@x.se","password":"p"}"#,
            r#"{"cmd":"sign_in","id":4,"provider":"streambim","region":"App","username":"a@x.se","password":"p"}"#,
            r#"{"cmd":"sign_in","id":5,"provider":"streambim","region":"app.se","username":"a@x.se","password":"p"}"#,
            r#"{"cmd":"sign_in","id":6,"provider":"streambim","region":"app","username":"  ","password":"p"}"#,
            r#"{"cmd":"sign_in","id":7,"provider":"streambim","region":"app","username":"a@x.se"}"#,
            r#"{"cmd":"sign_in","id":8,"provider":"streambim","region":"app","username":"a@x.se","password":""}"#,
            r#"{"cmd":"sign_in","id":9,"provider":"nope","region":"app"}"#,
        ] {
            let r = handle_line(line.as_bytes(), &hub, &tx);
            let v: Value = serde_json::from_str(&r[0]).unwrap();
            assert_eq!(v["ok"], false, "{line}: {v}");
            assert_eq!(v["type"], "ack");
            assert!(
                rx.try_recv().is_err(),
                "refused line reached the engine: {line}"
            );
        }
    }

    #[test]
    fn mfa_cancel_sign_out_and_regions_commands_validate_their_fields() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), true);

        let r = handle_line(
            br#"{"cmd":"sign_in_mfa","id":1,"provider":"streambim","account":"app","code":"123456"}"#,
            &hub,
            &tx,
        );
        assert_eq!(
            serde_json::from_str::<Value>(&r[0]).unwrap()["ok"],
            json!(true)
        );
        match rx.try_recv() {
            Ok(TrayCmd::SignInMfa {
                provider: Provider::StreamBim,
                account,
                code,
            }) => assert_eq!((account.as_str(), code.0.as_str()), ("app", "123456")),
            other => panic!("{other:?}"),
        }
        for line in [
            r#"{"cmd":"sign_in_mfa","id":2,"provider":"streambim","account":"app","code":"12345"}"#,
            r#"{"cmd":"sign_in_mfa","id":3,"provider":"streambim","account":"app","code":"1234567"}"#,
            r#"{"cmd":"sign_in_mfa","id":4,"provider":"streambim","account":"app","code":"12a456"}"#,
            r#"{"cmd":"sign_in_mfa","id":5,"provider":"acc","code":"123456"}"#,
            r#"{"cmd":"sign_in_mfa","id":6,"provider":"streambim","account":"app","code":123456}"#,
            r#"{"cmd":"sign_in_mfa","id":7,"provider":"nope","code":"123456"}"#,
        ] {
            let r = handle_line(line.as_bytes(), &hub, &tx);
            let v: Value = serde_json::from_str(&r[0]).unwrap();
            assert_eq!(v["ok"], false, "{line}: {v}");
            assert!(
                rx.try_recv().is_err(),
                "refused line reached the engine: {line}"
            );
        }

        // Cancel is valid for every provider.
        handle_line(
            br#"{"cmd":"cancel_sign_in","provider":"interaxo"}"#,
            &hub,
            &tx,
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayCmd::CancelSignIn {
                provider: Provider::Interaxo,
                account: None,
            })
        ));
        let r = handle_line(
            br#"{"cmd":"cancel_sign_in","id":8,"provider":"x"}"#,
            &hub,
            &tx,
        );
        assert_eq!(
            serde_json::from_str::<Value>(&r[0]).unwrap()["ok"],
            json!(false)
        );

        // Sign-out with and without a provider.
        handle_line(br#"{"cmd":"sign_out"}"#, &hub, &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayCmd::SignOut {
                provider: None,
                account: None
            })
        ));
        handle_line(br#"{"cmd":"sign_out","provider":"streambim"}"#, &hub, &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayCmd::SignOut {
                provider: Some(Provider::StreamBim),
                account: None,
            })
        ));
        let r = handle_line(br#"{"cmd":"sign_out","id":9,"provider":"x"}"#, &hub, &tx);
        assert_eq!(
            serde_json::from_str::<Value>(&r[0]).unwrap()["ok"],
            json!(false)
        );
        assert!(rx.try_recv().is_err());

        handle_line(br#"{"cmd":"streambim_regions"}"#, &hub, &tx);
        assert!(matches!(rx.try_recv(), Ok(TrayCmd::StreamBimRegions)));
    }

    #[test]
    fn passwords_and_codes_never_reach_an_ack_or_a_debug_string() {
        const PASSWORD: &str = "Hemligt-Lösen-7731";
        const CODE: &str = "548213";
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), true);
        let lines = [
            // accepted: the password reaches the engine, but never a text
            format!(r#"{{"cmd":"sign_in","id":1,"provider":"streambim","region":"app","username":"a@x.se","password":"{pw}"}}"#, pw = PASSWORD),
            // a password that is not text: serde would echo the value, the reader must not
            r#"{"cmd":"sign_in","id":2,"provider":"streambim","region":"app","username":"a@x.se","password":4711123}"#.to_string(),
            // a code that is not text
            format!(r#"{{"cmd":"sign_in_mfa","id":3,"provider":"streambim","code":{code}}}"#, code = CODE),
            // a code for another provider
            format!(r#"{{"cmd":"sign_in_mfa","id":4,"provider":"acc","code":"{code}"}}"#, code = CODE),
            // broken JSON that still contains the password
            format!(r#"{{"cmd":"sign_in","id":5,"provider":"streambim","password":"{pw}","extra":[}}"#, pw = PASSWORD),
        ];
        let mut seen: Vec<String> = Vec::new();
        for line in &lines {
            for reply in handle_line(line.as_bytes(), &hub, &tx) {
                seen.push(reply);
            }
        }
        while let Ok(cmd) = rx.try_recv() {
            seen.push(format!("{cmd:?}"));
        }
        assert!(seen.len() >= 4, "{seen:?}");
        for text in &seen {
            assert!(!text.contains(PASSWORD), "password leaked: {text}");
            assert!(!text.contains(CODE), "code leaked: {text}");
            assert!(!text.contains("4711123"), "password value leaked: {text}");
        }
        // The parsed command, too: its Debug output is what a log line would show.
        let parsed: Command = serde_json::from_str(&lines[0]).unwrap();
        assert!(!format!("{parsed:?}").contains(PASSWORD));
    }

    #[test]
    fn projects_event_names_the_provider_of_each_hub() {
        let hubs: HubList = vec![(
            HubInfo {
                id: "interaxo:c1".into(),
                name: "Interaxo – Byggstyrning".into(),
                region: Some("https://api.interaxo.se/v1".into()),
                provider: Provider::Interaxo,
            },
            Vec::new(),
        )];
        let v = projects_json(&hubs, false, Path::new(r"C:\Synka"));
        assert_eq!(v["hubs"][0]["provider"], "interaxo");
    }

    #[test]
    fn status_lists_every_account_in_order_without_user_ids() {
        let accounts = vec![
            AccountStatus {
                provider: Provider::Acc,
                account: None,
                label: "ACC",
                configured: true,
                signed_in: false,
                signing_in: false,
                user: None,
                host: None,
            },
            AccountStatus {
                provider: Provider::StreamBim,
                account: None,
                label: "StreamBIM",
                configured: true,
                signed_in: true,
                signing_in: false,
                user: Some(crate::auth::UserInfo {
                    user_id: "sb-secret-id".into(),
                    name: "Sven".into(),
                    email: "s@x.se".into(),
                }),
                host: Some("app.streambim.com".into()),
            },
            AccountStatus {
                provider: Provider::Interaxo,
                account: None,
                label: "Interaxo",
                configured: false,
                signed_in: false,
                signing_in: true,
                user: None,
                host: None,
            },
        ];
        let s = Status {
            accounts,
            text: "Synkad".into(),
            state: "synced",
            sync_root: r"C:\Synka".into(),
            engine_version: "x".into(),
            ..Default::default()
        };
        let v = status_json(&s);
        assert_eq!(v["signed_in"], true);
        let providers: Vec<&str> = v["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["provider"].as_str().unwrap())
            .collect();
        assert_eq!(providers, ["acc", "streambim", "interaxo"]);
        assert_eq!(
            v["accounts"][1]["user"],
            json!({"name":"Sven","email":"s@x.se"})
        );
        assert_eq!(v["accounts"][1]["host"], "app.streambim.com");
        assert_eq!(v["accounts"][2]["signing_in"], true);
        assert!(v["accounts"][0]["user"].is_null());
        assert!(
            !v.to_string().contains("sb-secret-id"),
            "user ids never reach the UI"
        );
    }

    #[test]
    fn line_limit_is_enforced() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let big = vec![b'a'; MAX_LINE + 10];
            let (mut a, b) = tokio::io::duplex(MAX_LINE * 2);
            tokio::spawn(async move {
                let _ = a.write_all(&big).await;
            });
            let mut rd = BufReader::new(b);
            let mut buf = Vec::new();
            assert!(read_line(&mut rd, &mut buf).await.is_err());
        });
    }

    /// Needs the real named pipe for the current user: cargo test -- --ignored
    #[tokio::test]
    #[ignore = "opens the real named pipe of the current user"]
    async fn pipe_hello_gets_status() {
        let hub = Arc::new(IpcHub::new(PathBuf::from(r"C:\Synka"), true));
        hub.on_msg(&UiMsg::Status(Status {
            text: "Synkad".into(),
            state: "synced",
            sync_root: r"C:\Synka".into(),
            engine_version: "test".into(),
            ..Default::default()
        }));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(serve(hub.clone(), tx));

        let name = pipe_name().unwrap();
        let mut client = None;
        for _ in 0..50 {
            match ClientOptions::new().open(&name) {
                Ok(c) => {
                    client = Some(c);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
        let client = client.expect("could not open the pipe");
        let (rd, mut wr) = tokio::io::split(client);
        wr.write_all(b"{\"cmd\":\"hello\",\"id\":1,\"version\":\"test\"}\n")
            .await
            .unwrap();

        let mut lines = BufReader::new(rd).lines();
        let mut got_status = false;
        for _ in 0..8 {
            let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
                .await
                .expect("timeout waiting for the pipe")
                .unwrap()
                .expect("pipe closed");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["type"] == "status" {
                assert_eq!(v["text"], "Synkad");
                got_status = true;
                break;
            }
        }
        server.abort();
        assert!(got_status);
    }

    #[test]
    fn pipe_guard_refuses_autodesk_names() {
        for ok in [
            r"\\.\pipe\synka-ui-S-1-5-21-1-2-3-1001",
            pipe_name().unwrap().as_str(),
        ] {
            assert!(check_pipe_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            r"\\.\pipe\Autodesk.DesktopConnector.Service",
            r"\\.\pipe\DesktopConnectorService",
            r"\\.\pipe\AUTODESK",
            r"\\.\pipe\x-desktopconnector-y",
        ] {
            let err = check_pipe_name(bad).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{bad}");
        }
        // The guard runs before any pipe is created, so this must fail without side effects.
        let err = create_instance(r"\\.\pipe\DesktopConnectorService-synka-test", 0, true)
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }
}

#[cfg(test)]
mod account_command_tests {
    use super::*;
    use crate::app::{AccountStatus, StreamBimServer};

    /// The ack of one command line, and the command the engine would get (if any).
    fn send(line: &str) -> (Value, Option<TrayCmd>) {
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), true);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let reply = handle_line(line.as_bytes(), &hub, &tx);
        // A success without an id is silent: no ack line.
        let ack: Value = reply
            .first()
            .map(|line| serde_json::from_str(line).unwrap())
            .unwrap_or_else(|| json!({ "ok": true }));
        (ack, rx.try_recv().ok())
    }

    fn accepted(line: &str) -> TrayCmd {
        let (ack, cmd) = send(line);
        assert_eq!(ack["ok"], true, "{line}: {ack}");
        cmd.unwrap_or_else(|| panic!("{line}: no command reached the engine"))
    }

    fn refused(line: &str) {
        let (ack, cmd) = send(line);
        assert_eq!(ack["ok"], false, "{line}: {ack}");
        assert!(cmd.is_none(), "refused line reached the engine: {line}");
    }

    fn sign_in_with(server: &str) -> String {
        format!(
            r#"{{"cmd":"sign_in","id":1,"provider":"streambim",{server},"username":"a@x.se","password":"pw-test"}}"#
        )
    }

    #[test]
    fn sign_in_takes_a_region_or_a_custom_address_and_exactly_one() {
        match accepted(&sign_in_with(r#""region":"japan""#)) {
            TrayCmd::SignIn {
                streambim: Some(login),
                ..
            } => assert_eq!(login.server, StreamBimServer::Region("japan".into())),
            other => panic!("{other:?}"),
        }
        match accepted(&sign_in_with(r#""url":"https://streambim.example.com/""#)) {
            TrayCmd::SignIn {
                streambim: Some(login),
                ..
            } => assert_eq!(
                login.server,
                StreamBimServer::Url("https://streambim.example.com/".into())
            ),
            other => panic!("{other:?}"),
        }
        // A region that is a streambim.com host is an address too.
        accepted(&sign_in_with(r#""url":"https://japan.streambim.com""#));

        refused(&sign_in_with(
            r#""region":"app","url":"https://streambim.example.com""#,
        ));
        refused(&sign_in_with(r#""region":null,"url":null"#));
        for url in [
            "http://streambim.example.com",
            "https://streambim.example.com:443",
            "https://streambim.example.com/path",
            "https://streambim.example.com?x=1",
            "https://user@streambim.example.com",
            "https://192.168.0.10",
            "https://localhost",
            "streambim.example.com",
        ] {
            refused(&sign_in_with(&format!(r#""url":"{url}""#)));
        }
    }

    #[test]
    fn mfa_names_the_account_and_checks_the_key() {
        match accepted(
            r#"{"cmd":"sign_in_mfa","id":1,"provider":"streambim","account":"japan","code":"123456"}"#,
        ) {
            TrayCmd::SignInMfa {
                provider: Provider::StreamBim,
                account,
                ..
            } => assert_eq!(account, "japan"),
            other => panic!("{other:?}"),
        }
        accepted(
            r#"{"cmd":"sign_in_mfa","provider":"streambim","account":"streambim.example.com","code":"123456"}"#,
        );
        // No account, an empty one, a key that is not one, and a region spelled as a host.
        for account in [
            r#""account":null"#,
            r#""account":"""#,
            r#""account":"Bad Key""#,
            r#""account":"app.streambim.com""#,
        ] {
            refused(&format!(
                r#"{{"cmd":"sign_in_mfa","provider":"streambim",{account},"code":"123456"}}"#
            ));
        }
        refused(r#"{"cmd":"sign_in_mfa","provider":"streambim","code":"123456"}"#);
    }

    #[test]
    fn cancel_and_sign_out_take_an_account_only_for_streambim() {
        match accepted(r#"{"cmd":"cancel_sign_in","provider":"streambim","account":"japan"}"#) {
            TrayCmd::CancelSignIn {
                provider: Provider::StreamBim,
                account,
            } => assert_eq!(account.as_deref(), Some("japan")),
            other => panic!("{other:?}"),
        }
        match accepted(r#"{"cmd":"cancel_sign_in","provider":"streambim"}"#) {
            TrayCmd::CancelSignIn { account, .. } => assert_eq!(account, None),
            other => panic!("{other:?}"),
        }
        refused(r#"{"cmd":"cancel_sign_in","provider":"acc","account":"app"}"#);
        match accepted(r#"{"cmd":"cancel_sign_in","provider":"acc","account":null}"#) {
            TrayCmd::CancelSignIn { account, .. } => assert_eq!(account, None),
            other => panic!("{other:?}"),
        }

        match accepted(r#"{"cmd":"sign_out","provider":"streambim","account":"app"}"#) {
            TrayCmd::SignOut {
                provider: Some(Provider::StreamBim),
                account,
            } => assert_eq!(account.as_deref(), Some("app")),
            other => panic!("{other:?}"),
        }
        match accepted(r#"{"cmd":"sign_out","provider":"acc","account":null}"#) {
            TrayCmd::SignOut {
                provider: Some(Provider::Acc),
                account: None,
            } => {}
            other => panic!("{other:?}"),
        }
        refused(r#"{"cmd":"sign_out","account":"app"}"#);
        refused(r#"{"cmd":"sign_out","provider":"interaxo","account":"app"}"#);
        refused(r#"{"cmd":"sign_out","provider":"streambim","account":"Bad Key"}"#);
    }

    #[test]
    fn status_lists_each_streambim_account_with_its_key_and_host() {
        let streambim = |key: &str, host: &str, signed_in: bool| AccountStatus {
            provider: Provider::StreamBim,
            account: Some(key.into()),
            label: "StreamBIM",
            configured: true,
            signed_in,
            signing_in: !signed_in,
            user: signed_in.then(|| crate::auth::UserInfo {
                user_id: "u".into(),
                name: "Ada".into(),
                email: "ada@example.se".into(),
            }),
            host: Some(host.into()),
        };
        let acc = AccountStatus::signed_out(Provider::Acc);
        let status = Status {
            accounts: vec![
                acc,
                streambim("app", "app.streambim.com", true),
                streambim("japan", "japan.streambim.com", false),
                AccountStatus::signed_out(Provider::Interaxo),
            ],
            ..Default::default()
        };
        let v = status_json(&status);
        let accounts = v["accounts"].as_array().unwrap();
        let shape: Vec<(String, Value, Value)> = accounts
            .iter()
            .map(|a| {
                (
                    a["provider"].as_str().unwrap().to_string(),
                    a["account"].clone(),
                    a["host"].clone(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                ("acc".into(), Value::Null, Value::Null),
                ("streambim".into(), json!("app"), json!("app.streambim.com")),
                (
                    "streambim".into(),
                    json!("japan"),
                    json!("japan.streambim.com")
                ),
                ("interaxo".into(), Value::Null, Value::Null),
            ]
        );
        assert_eq!(accounts[1]["label"], "StreamBIM");
        assert_eq!(accounts[1]["signed_in"], true);
        assert_eq!(accounts[1]["user"]["email"], "ada@example.se");
        assert_eq!(accounts[2]["signing_in"], true);
        assert!(accounts[2]["user"].is_null());
        assert_eq!(v["signed_in"], true, "any account signed in");
        // Without a status yet, the snapshot names ACC and Interaxo only.
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), true);
        let first: Value = serde_json::from_str(&hub.snapshot()[0]).unwrap();
        let providers: Vec<&str> = first["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["provider"].as_str().unwrap())
            .collect();
        assert_eq!(providers, ["acc", "interaxo"]);
    }
}

#[cfg(test)]
mod interaxo_off_tests {
    use super::*;

    /// The Interaxo refusal text the ack carries while Interaxo is off.
    const OFF: &str = "Interaxo-inloggning är avstängd i den här versionen.";

    /// The ack of one command line on a hub with Interaxo on or off, and the command it sent (if any).
    fn send(line: &str, interaxo_enabled: bool) -> (Value, Option<TrayCmd>) {
        let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), interaxo_enabled);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let reply = handle_line(line.as_bytes(), &hub, &tx);
        let ack: Value = reply
            .first()
            .map(|line| serde_json::from_str(line).unwrap())
            .expect("an ack for a command with an id");
        (ack, rx.try_recv().ok())
    }

    #[test]
    fn interaxo_sign_in_is_refused_in_the_ack_while_it_is_off() {
        let (ack, cmd) = send(r#"{"cmd":"sign_in","id":1,"provider":"interaxo"}"#, false);
        assert_eq!(ack["ok"], false, "{ack}");
        assert_eq!(ack["id"], 1);
        assert_eq!(ack["error"], OFF);
        assert!(cmd.is_none(), "a refused sign_in reached the engine");

        let (ack, cmd) = send(r#"{"cmd":"sign_in","id":2,"provider":"interaxo"}"#, true);
        assert_eq!(ack["ok"], true, "{ack}");
        assert!(matches!(
            cmd,
            Some(TrayCmd::SignIn {
                provider: Provider::Interaxo,
                streambim: None
            })
        ));
    }

    #[test]
    fn interaxo_settings_are_refused_in_the_ack_while_it_is_off() {
        for line in [
            r#"{"cmd":"set_setting","id":1,"key":"interaxo_client_id","value":"ix-client"}"#,
            r#"{"cmd":"set_setting","id":2,"key":"interaxo_redirect_uri","value":""}"#,
            r#"{"cmd":"set_setting","id":3,"key":"interaxo_client_secret","value":"ix-secret"}"#,
            r#"{"cmd":"set_setting","id":4,"key":"interaxo_enabled","value":true}"#,
        ] {
            let (ack, cmd) = send(line, false);
            assert_eq!(ack["ok"], false, "{line}: {ack}");
            assert_eq!(ack["error"], OFF, "{line}");
            assert!(
                cmd.is_none(),
                "a refused setting reached the engine: {line}"
            );
        }

        let (ack, cmd) = send(
            r#"{"cmd":"set_setting","id":5,"key":"interaxo_client_id","value":"ix-client"}"#,
            true,
        );
        assert_eq!(ack["ok"], true, "{ack}");
        assert!(matches!(
            cmd,
            Some(TrayCmd::SetSetting { ref key, .. }) if key == "interaxo_client_id"
        ));
    }

    #[test]
    fn interaxo_cancel_and_sign_out_stay_harmless_while_it_is_off() {
        let (ack, cmd) = send(
            r#"{"cmd":"cancel_sign_in","id":1,"provider":"interaxo"}"#,
            false,
        );
        assert_eq!(ack["ok"], true, "{ack}");
        assert!(matches!(
            cmd,
            Some(TrayCmd::CancelSignIn {
                provider: Provider::Interaxo,
                account: None
            })
        ));

        // Sign-out still reaches the engine, so a session from an earlier run can be cleared.
        let (ack, cmd) = send(r#"{"cmd":"sign_out","id":2,"provider":"interaxo"}"#, false);
        assert_eq!(ack["ok"], true, "{ack}");
        assert!(matches!(
            cmd,
            Some(TrayCmd::SignOut {
                provider: Some(Provider::Interaxo),
                account: None
            })
        ));
    }

    #[test]
    fn a_snapshot_before_the_first_status_names_interaxo_only_while_it_is_on() {
        let providers = |enabled: bool| -> Vec<String> {
            let hub = IpcHub::new(PathBuf::from(r"C:\Synka"), enabled);
            let first: Value = serde_json::from_str(&hub.snapshot()[0]).unwrap();
            first["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a["provider"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(providers(false), ["acc"]);
        assert_eq!(providers(true), ["acc", "interaxo"]);
    }
}

#[cfg(test)]
mod acc_only_tests {
    use super::*;

    /// The ack of one command line on the ACC-only hub (main.rs builds it from `Config::acc_only`,
    /// which also turns Interaxo off), and the command it sent (if any).
    fn send(line: &str) -> (Value, Option<TrayCmd>) {
        let hub = IpcHub::offering(PathBuf::from(r"C:\Synka"), false, false);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let reply = handle_line(line.as_bytes(), &hub, &tx);
        let ack: Value = reply
            .first()
            .map(|line| serde_json::from_str(line).unwrap())
            .expect("an ack for a command with an id");
        (ack, rx.try_recv().ok())
    }

    #[test]
    fn streambim_and_interaxo_are_refused_and_nothing_reaches_the_engine() {
        for (line, error) in [
            (
                r#"{"cmd":"sign_in","id":1,"provider":"streambim","region":"app","username":"a@b.se","password":"pw"}"#,
                config::STREAMBIM_OFF_TEXT,
            ),
            (
                r#"{"cmd":"sign_in_mfa","id":2,"provider":"streambim","account":"app","code":"123456"}"#,
                config::STREAMBIM_OFF_TEXT,
            ),
            (
                r#"{"cmd":"streambim_regions","id":3}"#,
                config::STREAMBIM_OFF_TEXT,
            ),
            (
                r#"{"cmd":"sign_in","id":4,"provider":"interaxo"}"#,
                config::INTERAXO_OFF_TEXT,
            ),
        ] {
            let (ack, cmd) = send(line);
            assert_eq!(ack["ok"], false, "{line}: {ack}");
            assert_eq!(ack["error"], error, "{line}");
            assert!(
                cmd.is_none(),
                "a refused command reached the engine: {line}"
            );
        }
    }

    #[test]
    fn acc_sign_in_still_works() {
        let (ack, cmd) = send(r#"{"cmd":"sign_in","id":1,"provider":"acc"}"#);
        assert_eq!(ack["ok"], true, "{ack}");
        assert!(matches!(
            cmd,
            Some(TrayCmd::SignIn {
                provider: Provider::Acc,
                streambim: None
            })
        ));
    }
}
