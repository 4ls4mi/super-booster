//! In-place updates from GitHub Releases, ported from the Qt `Updater`.
//!
//! Network work runs on worker threads; `tick()` runs on the UI thread about
//! ten times a second, applies results, drives the timers and watches the
//! hand-off marker files written by `super_booster_update_helper.exe`.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use url::Url;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const RELEASE_API: &str = "https://api.github.com/repos/4ls4mi/super-booster/releases/latest";
const RELEASE_MANIFEST: &str =
    "https://github.com/4ls4mi/super-booster/releases/latest/download/super-booster-update.json";
pub const RELEASES_PAGE: &str = "https://github.com/4ls4mi/super-booster/releases";
const PUSH_URL: &str = "wss://super-booster-release-push.auralis-updates.workers.dev/events";
const MAX_METADATA: u64 = 512 * 1024;
const MAX_INSTALLER: u64 = 256 * 1024 * 1024;
const CHECK_INTERVAL: Duration = Duration::from_secs(15 * 60);
const REMINDER_MS: i64 = 60 * 60 * 1000;
const HINT_THROTTLE: Duration = Duration::from_secs(15);
const BACKGROUND_RETRY_MS: i64 = 60 * 60 * 1000;
const HELPER: &str = "super_booster_update_helper.exe";

// ----- Version and URL rules ---------------------------------------------

fn parse_stable(v: &str) -> Option<[u64; 3]> {
    let parts: Vec<&str> = v.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut out = [0u64; 3];
    for (i, p) in parts.iter().enumerate() {
        let ok = !p.is_empty()
            && p.len() <= 9
            && p.bytes().all(|b| b.is_ascii_digit())
            && !(p.len() > 1 && p.starts_with('0'));
        if !ok {
            return None;
        }
        out[i] = p.parse().ok()?;
    }
    Some(out)
}

/// True when `candidate` is a plain x.y.z release newer than `installed`.
pub fn newer(candidate: &str, installed: &str) -> bool {
    let Some(c) = parse_stable(candidate) else { return false };
    let i = installed
        .split('.')
        .map(|p| p.parse::<u64>().unwrap_or(0))
        .chain(std::iter::repeat(0))
        .take(3)
        .collect::<Vec<_>>();
    c > [i[0], i[1], i[2]]
}

fn https_url(u: &Url) -> bool {
    u.scheme() == "https"
        && u.username().is_empty()
        && u.password().is_none()
        && u.port().map_or(true, |p| p == 443)
        && u.fragment().is_none()
}

fn valid_download_url(u: &Url, initial: &Url) -> bool {
    https_url(u) && (u == initial || u.host_str() == Some("release-assets.githubusercontent.com"))
}

fn valid_manifest_redirect(u: &Url) -> bool {
    if !https_url(u) {
        return false;
    }
    if u.host_str() == Some("release-assets.githubusercontent.com") {
        return true;
    }
    let path = u.path();
    let ok_path = path
        .strip_prefix("/4ls4mi/super-booster/releases/download/v")
        .and_then(|rest| rest.strip_suffix("/super-booster-update.json"))
        .is_some_and(|tag| {
            let p: Vec<&str> = tag.split('.').collect();
            p.len() == 3 && p.iter().all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        });
    u.host_str() == Some("github.com") && u.query().is_none() && ok_path
}

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: String,
    pub file: String,
    pub notes: String,
    pub url: Url,
    pub sha256: [u8; 32],
    pub size: u64,
}

fn parse_hex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
        out[i] = u8::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()?;
    }
    Some(out)
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Returns (valid, newer release). A valid payload without a newer release means "up to date".
pub fn parse_release(payload: &[u8], installed: &str) -> (bool, Option<Release>) {
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(payload) else { return (false, None) };
    if json.get("draft") != Some(&serde_json::Value::Bool(false))
        || json.get("prerelease") != Some(&serde_json::Value::Bool(false))
    {
        return (false, None);
    }
    let tag = json.get("tag_name").and_then(|v| v.as_str()).unwrap_or("");
    let Some(version) = tag.strip_prefix('v') else { return (false, None) };
    if !newer(version, "0.0.0") {
        return (false, None);
    }
    if !newer(version, installed) {
        return (true, None);
    }
    let file = format!("SuperBooster-{version}-windows-x64-setup.exe");
    let Ok(expected) = Url::parse(&format!(
        "https://github.com/4ls4mi/super-booster/releases/download/{tag}/{file}"
    )) else {
        return (false, None);
    };
    for asset in json.get("assets").and_then(|a| a.as_array()).into_iter().flatten() {
        let s = |k: &str| asset.get(k).and_then(|v| v.as_str()).unwrap_or("");
        if s("name") != file || s("state") != "uploaded" || Url::parse(s("browser_download_url")).ok() != Some(expected.clone()) {
            continue;
        }
        let Some(digest) = s("digest").strip_prefix("sha256:").and_then(parse_hex32) else { continue };
        let size = asset.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        if !(1024..=MAX_INSTALLER).contains(&size) {
            continue;
        }
        let notes: String = json.get("body").and_then(|v| v.as_str()).unwrap_or("").chars().take(16000).collect();
        return (true, Some(Release { version: version.into(), file, notes, url: expected, sha256: digest, size }));
    }
    (false, None)
}

// ----- Preferences (booster_update.ini, the same file the Qt app used) ----

struct Prefs {
    path: PathBuf,
    values: BTreeMap<String, String>,
}

impl Prefs {
    fn load(path: PathBuf) -> Self {
        let mut values = BTreeMap::new();
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    values.insert(k.trim().to_owned(), v.trim().to_owned());
                }
            }
        }
        Self { path, values }
    }
    fn get(&self, k: &str) -> Option<&str> {
        self.values.get(k).map(String::as_str)
    }
    fn bool(&self, k: &str, default: bool) -> bool {
        self.get(k).map_or(default, |v| v == "true")
    }
    fn i64(&self, k: &str) -> i64 {
        self.get(k).and_then(|v| v.parse().ok()).unwrap_or(0)
    }
    fn set(&mut self, k: &str, v: impl ToString) {
        self.values.insert(k.into(), v.to_string());
        self.save();
    }
    fn remove(&mut self, k: &str) {
        self.values.remove(k);
        self.save();
    }
    fn save(&self) {
        let mut text = String::from("[General]\n");
        for (k, v) in &self.values {
            text.push_str(&format!("{k}={v}\n"));
        }
        let tmp = self.path.with_extension("ini.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(tmp, &self.path);
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

// ----- Networking (worker threads) -----------------------------------------

fn agent() -> Option<ureq::Agent> {
    let tls = native_tls::TlsConnector::new().ok()?;
    Some(
        ureq::AgentBuilder::new()
            .tls_connector(std::sync::Arc::new(tls))
            .redirects(0)
            .timeout_connect(Duration::from_secs(30))
            .timeout_read(Duration::from_secs(30))
            .user_agent(&format!("Super-Booster/{CURRENT_VERSION}"))
            .build(),
    )
}

fn read_limited(resp: ureq::Response, limit: u64) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    resp.into_reader().take(limit + 1).read_to_end(&mut body).ok()?;
    (body.len() as u64 <= limit).then_some(body)
}

/// Result of a check: Ok(None) = up to date, Ok(Some) = newer release, Err = could not verify.
fn fetch_release() -> Result<Option<Release>, ()> {
    let agent = agent().ok_or(())?;
    // 1. The GitHub API.
    if let Ok(resp) = agent
        .get(RELEASE_API)
        .set("Accept", "application/vnd.github+json")
        .set("X-GitHub-Api-Version", "2022-11-28")
        .call()
    {
        if resp.status() == 200 {
            if let Some(body) = read_limited(resp, MAX_METADATA) {
                let (valid, release) = parse_release(&body, CURRENT_VERSION);
                if valid {
                    return Ok(release);
                }
            }
        }
    }
    // 2. The release manifest (survives API rate limits), following only expected redirects.
    let mut url = Url::parse(RELEASE_MANIFEST).map_err(|_| ())?;
    for _ in 0..=3 {
        let resp = agent.get(url.as_str()).call().map_err(|_| ())?;
        match resp.status() {
            200 => {
                let body = read_limited(resp, MAX_METADATA).ok_or(())?;
                return match parse_release(&body, CURRENT_VERSION) {
                    (true, r) => Ok(r),
                    _ => Err(()),
                };
            }
            300..=399 => {
                let target = resp.header("location").and_then(|l| url.join(l).ok()).ok_or(())?;
                if !valid_manifest_redirect(&target) {
                    return Err(());
                }
                url = target;
            }
            _ => return Err(()),
        }
    }
    Err(())
}

fn download(release: &Release, dest: &Path, tx: &Sender<Msg>) -> Result<(), ()> {
    let agent = agent().ok_or(())?;
    let mut url = release.url.clone();
    for _ in 0..=3 {
        if !valid_download_url(&url, &release.url) {
            return Err(());
        }
        let resp = agent.get(url.as_str()).call().map_err(|_| ())?;
        match resp.status() {
            200 => {
                let tmp = dest.with_extension("partial");
                let mut file = std::fs::File::create(&tmp).map_err(|_| ())?;
                let mut reader = resp.into_reader();
                let mut hasher = Sha256::new();
                let mut received: u64 = 0;
                let mut buf = vec![0u8; 256 * 1024];
                let mut last_report = Instant::now();
                loop {
                    let n = reader.read(&mut buf).map_err(|_| ())?;
                    if n == 0 {
                        break;
                    }
                    if received + n as u64 > release.size {
                        return Err(());
                    }
                    std::io::Write::write_all(&mut file, &buf[..n]).map_err(|_| ())?;
                    hasher.update(&buf[..n]);
                    received += n as u64;
                    if last_report.elapsed() > Duration::from_millis(100) {
                        last_report = Instant::now();
                        let _ = tx.send(Msg::Progress(received as f64 / release.size as f64));
                    }
                }
                file.sync_all().map_err(|_| ())?;
                drop(file);
                let digest: [u8; 32] = hasher.finalize().into();
                if received != release.size || digest != release.sha256 {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(());
                }
                std::fs::rename(&tmp, dest).map_err(|_| ())?;
                return Ok(());
            }
            300..=399 => {
                url = resp.header("location").and_then(|l| url.join(l).ok()).ok_or(())?;
            }
            _ => return Err(()),
        }
    }
    Err(())
}

/// Listens for release push hints. A hint only triggers a GitHub check.
fn push_listener(tx: Sender<Msg>) {
    let mut delay = Duration::from_secs(2);
    loop {
        let connected = (|| -> Option<()> {
            let url = Url::parse(PUSH_URL).ok()?;
            let host = url.host_str()?.to_owned();
            let stream = std::net::TcpStream::connect((host.as_str(), 443)).ok()?;
            stream.set_read_timeout(Some(Duration::from_secs(120))).ok()?;
            let (mut socket, _) = tungstenite::client_tls(PUSH_URL, stream).ok()?;
            let _ = tx.send(Msg::PushConnected);
            delay = Duration::from_secs(2);
            loop {
                match socket.read() {
                    Ok(tungstenite::Message::Text(text)) if text.len() <= 4096 => {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(text.as_str()) {
                            if v.get("type").and_then(|t| t.as_str()) == Some("release") {
                                if let Some(ver) = v.get("version").and_then(|t| t.as_str()) {
                                    if tx.send(Msg::Hint(ver.to_owned())).is_err() {
                                        return None;
                                    }
                                }
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(e))
                        if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) =>
                    {
                        // Keep the connection alive through idle periods.
                        let _ = socket.send(tungstenite::Message::Ping(Vec::new().into()));
                    }
                    Err(_) => return Some(()),
                }
            }
        })();
        if connected.is_none() && tx.send(Msg::Ping).is_err() {
            return; // the app is gone
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_secs(300));
    }
}

// ----- State machine (UI thread) --------------------------------------------

enum Msg {
    Checked { manual: bool, result: Result<Option<Release>, ()> },
    Progress(f64),
    Downloaded(Result<(), ()>),
    Hint(String),
    PushConnected,
    Ping,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Checking,
    Current,
    Available,
    Downloading,
    Ready,
    Installing,
    Error,
}

pub enum Event {
    /// Show the update offer (corner popup or details window, per preference).
    Offer,
    /// Also show a Windows notification for this version.
    Notify(String),
    /// The helper is ready to install: quit the app now.
    InstallReady,
}

struct Handoff {
    started: Instant,
    background: bool,
}

pub struct Updater {
    prefs: Prefs,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    started: bool,
    pub state: State,
    pub error: String,
    pub progress: f64,
    pub release: Option<Release>,
    pub background_install_allowed: bool,
    check_in_flight: bool,
    last_check: Option<Instant>,
    next_periodic: Option<Instant>,
    first_check_at: Option<Instant>,
    push_started: bool,
    hint_version: String,
    hint_checks: u32,
    hint_due: Option<Instant>,
    reminder_due: Option<Instant>,
    offered_version: String,
    staging: Option<PathBuf>,
    helper_staged: bool,
    handoff: Option<Handoff>,
    events: Vec<Event>,
    /// Set when anything shown in the UI changed.
    pub dirty: bool,
}

impl Updater {
    pub fn new(app_dir: &Path) -> Self {
        let (tx, rx) = channel();
        Self {
            prefs: Prefs::load(app_dir.join("booster_update.ini")),
            tx,
            rx,
            started: false,
            state: State::Idle,
            error: String::new(),
            progress: 0.0,
            release: None,
            background_install_allowed: false,
            check_in_flight: false,
            last_check: None,
            next_periodic: None,
            first_check_at: None,
            push_started: false,
            hint_version: String::new(),
            hint_checks: 0,
            hint_due: None,
            reminder_due: None,
            offered_version: String::new(),
            staging: None,
            helper_staged: false,
            handoff: None,
            events: Vec::new(),
            dirty: true,
        }
    }

    pub fn version(&self) -> &str {
        self.release.as_ref().map_or("", |r| r.version.as_str())
    }

    pub fn automatic(&self) -> bool {
        self.prefs.bool("automatic", true)
    }
    pub fn auto_install(&self) -> bool {
        self.prefs.bool("autoInstallUpdates", false)
    }
    fn checks_enabled(&self) -> bool {
        self.automatic() || self.auto_install()
    }
    pub fn notification_mode(&self) -> &str {
        match self.prefs.get("notificationMode") {
            Some(m @ ("quiet" | "toast" | "dialog")) => m,
            _ => "notify",
        }
    }
    fn busy(&self) -> bool {
        matches!(self.state, State::Downloading | State::Installing)
    }

    fn set_state(&mut self, state: State, error: &str) {
        self.state = state;
        self.error = error.into();
        self.dirty = true;
    }

    pub fn start(&mut self) {
        self.started = true;
        self.configure();
    }

    fn configure(&mut self) {
        if self.started && self.checks_enabled() {
            self.next_periodic = Some(Instant::now() + CHECK_INTERVAL);
            self.first_check_at = Some(Instant::now() + Duration::from_millis(700));
            self.schedule_reminder();
        } else {
            self.next_periodic = None;
            self.first_check_at = None;
            self.hint_due = None;
            self.reminder_due = None;
            self.hint_version.clear();
            self.hint_checks = 0;
        }
    }

    pub fn set_automatic(&mut self, on: bool) {
        if on != self.automatic() {
            self.prefs.set("automatic", on);
            self.dirty = true;
            self.configure();
        }
    }

    pub fn set_auto_install(&mut self, on: bool) {
        if on != self.auto_install() {
            self.prefs.set("autoInstallUpdates", on);
            self.offered_version.clear();
            self.dirty = true;
            self.configure();
            self.handle_verified_release();
        }
    }

    pub fn set_notification_mode(&mut self, mode: &str) {
        if matches!(mode, "quiet" | "toast" | "notify" | "dialog") && mode != self.notification_mode() {
            self.prefs.set("notificationMode", mode);
            self.dirty = true;
            self.offered_version.clear();
            self.offer_release();
        }
    }

    pub fn set_background_install_allowed(&mut self, allowed: bool) {
        if self.background_install_allowed != allowed {
            self.background_install_allowed = allowed;
            if allowed && self.auto_install() {
                self.handle_verified_release();
            }
        }
    }

    pub fn check(&mut self) {
        self.check_release(true);
    }

    fn check_release(&mut self, manual: bool) {
        if !self.started || (!manual && !self.checks_enabled()) || self.check_in_flight || self.busy() {
            return;
        }
        self.last_check = Some(Instant::now());
        if manual || (self.version().is_empty() && self.state != State::Current) {
            self.set_state(State::Checking, "");
        }
        self.check_in_flight = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = fetch_release();
            let _ = tx.send(Msg::Checked { manual, result });
        });
    }

    fn apply_check(&mut self, manual: bool, result: Result<Option<Release>, ()>) {
        self.check_in_flight = false;
        let next = match result {
            Ok(next) => next,
            Err(()) => {
                if manual {
                    self.set_state(State::Error, "Could not verify the latest release on GitHub. Try again or open the releases page.");
                } else if self.state == State::Checking {
                    self.set_state(State::Idle, "");
                } else if self.state == State::Ready && self.auto_install() {
                    self.handle_verified_release();
                }
                return;
            }
        };
        if next.as_ref().map(|r| (&r.version, r.sha256)) != self.release.as_ref().map(|r| (&r.version, r.sha256)) {
            self.discard_download();
        }
        self.release = next;
        let state = if self.version().is_empty() {
            State::Current
        } else if self.staging.is_some() && self.state == State::Ready {
            State::Ready
        } else {
            State::Available
        };
        self.set_state(state, "");
        if !self.hint_version.is_empty() && !newer(&self.hint_version, self.version()) {
            self.hint_version.clear();
            self.hint_checks = 0;
            self.hint_due = None;
        }
        self.handle_verified_release();
    }

    fn handle_verified_release(&mut self) {
        if !self.started || self.version().is_empty() || self.busy() || self.check_in_flight {
            return;
        }
        if !self.auto_install() {
            self.offer_release();
            return;
        }
        // A failed installation can relaunch the unchanged app. Give it time before retrying.
        if self.prefs.get("backgroundAttemptVersion") == Some(self.version())
            && now_ms() < self.prefs.i64("backgroundRetryAfter")
        {
            return;
        }
        match self.state {
            State::Available => self.download(),
            State::Ready if self.background_install_allowed => self.begin_install(true),
            _ => {}
        }
    }

    fn offer_release(&mut self) {
        let v = self.version().to_owned();
        if !self.automatic()
            || self.auto_install()
            || v.is_empty()
            || self.notification_mode() == "quiet"
            || v == self.offered_version
            || self.prefs.get("dismissedVersion") == Some(v.as_str())
        {
            return;
        }
        if self.prefs.get("reminderVersion") == Some(v.as_str()) && self.prefs.i64("remindAfter") > now_ms() {
            self.schedule_reminder();
            return;
        }
        self.offered_version = v.clone();
        if self.notification_mode() == "notify" {
            self.events.push(Event::Notify(v));
        }
        self.events.push(Event::Offer);
    }

    fn schedule_reminder(&mut self) {
        let remaining = self.prefs.i64("remindAfter") - now_ms();
        if remaining > 0 {
            self.reminder_due = Some(Instant::now() + Duration::from_millis(remaining.min(REMINDER_MS) as u64));
        }
    }

    pub fn remind_later(&mut self) {
        if self.version().is_empty() {
            return;
        }
        let v = self.version().to_owned();
        self.prefs.set("reminderVersion", v);
        self.prefs.set("remindAfter", now_ms() + REMINDER_MS);
        self.schedule_reminder();
    }

    pub fn dismiss(&mut self) {
        if self.version().is_empty() {
            return;
        }
        let v = self.version().to_owned();
        self.prefs.set("dismissedVersion", v);
        self.prefs.remove("reminderVersion");
        self.prefs.remove("remindAfter");
        self.reminder_due = None;
    }

    pub fn download(&mut self) {
        if !self.started || self.busy() || self.check_in_flight {
            return;
        }
        let Some(release) = self.release.clone() else { return };
        self.discard_download();
        let dir = std::env::temp_dir().join(format!(
            "super-booster-update-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos())
        ));
        if std::fs::create_dir(&dir).is_err() {
            self.set_state(State::Error, "Could not create a temporary installer file.");
            return;
        }
        let dest = dir.join(&release.file);
        self.staging = Some(dir);
        self.progress = 0.0;
        self.set_state(State::Downloading, "");
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = download(&release, &dest, &tx);
            let _ = tx.send(Msg::Downloaded(result));
        });
    }

    pub fn install(&mut self) {
        self.begin_install(false);
    }

    fn begin_install(&mut self, background: bool) {
        if self.state != State::Ready || self.handoff.is_some() {
            return;
        }
        let (Some(staging), Some(release)) = (self.staging.clone(), self.release.clone()) else { return };
        let exe = std::env::current_exe().unwrap_or_default();
        let app_dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
        let helper = staging.join(HELPER);
        if !self.helper_staged {
            if std::fs::copy(app_dir.join(HELPER), &helper).is_err() {
                self.set_state(State::Error, "The update helper is missing. Install from the releases page.");
                return;
            }
            self.helper_staged = true;
        }
        let mut cmd = std::process::Command::new(&helper);
        cmd.current_dir(&staging).args([
            std::process::id().to_string(),
            app_dir.display().to_string(),
            staging.join(&release.file).display().to_string(),
            to_hex(&release.sha256),
            release.size.to_string(),
            release.version.clone(),
        ]);
        if background {
            cmd.arg("--background");
        }
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }
        if cmd.spawn().is_err() {
            self.set_state(State::Error, "Could not start the update installer. Try again or open the releases page.");
            return;
        }
        self.handoff = Some(Handoff { started: Instant::now(), background });
        self.set_state(State::Installing, "");
    }

    fn watch_handoff(&mut self) {
        let (Some(h), Some(dir)) = (self.handoff.as_ref(), self.staging.clone()) else { return };
        let (background, started) = (h.background, h.started);
        let ready = dir.join("update-ready");
        let cancel = dir.join("update-cancel");
        let cancelled = dir.join("update-cancelled");
        if background && cancelled.exists() {
            self.handoff = None;
            if std::fs::remove_file(&ready).is_err()
                || std::fs::remove_file(&cancel).is_err()
                || std::fs::remove_file(&cancelled).is_err()
            {
                self.discard_download();
                self.set_state(State::Available, "");
            } else {
                self.set_state(State::Ready, "");
            }
            self.handle_verified_release();
            return;
        }
        if dir.join("update-error.txt").exists() || started.elapsed() >= Duration::from_secs(15) && !ready.exists() {
            self.handoff = None;
            self.discard_download();
            self.set_state(State::Error, "Could not prepare the in-place update. You can install it from the releases page.");
        } else if ready.exists() {
            if background && cancel.exists() {
                return;
            }
            if background && (!self.auto_install() || !self.background_install_allowed) {
                if std::fs::write(&cancel, "cancelled\n").is_ok() {
                    return;
                }
                self.handoff = None;
                self.discard_download();
                self.set_state(State::Error, "Could not defer the background update. Check for updates to try again.");
                return;
            }
            self.handoff = None;
            if std::fs::write(dir.join("update-confirm"), "confirmed\n").is_err() {
                self.discard_download();
                self.set_state(State::Error, "Could not confirm the update. You can install it from the releases page.");
                return;
            }
            if background {
                let v = self.version().to_owned();
                self.prefs.set("backgroundAttemptVersion", v);
                self.prefs.set("backgroundRetryAfter", now_ms() + BACKGROUND_RETRY_MS);
            }
            // The helper owns the staging folder from here on.
            self.staging = None;
            self.events.push(Event::InstallReady);
        }
    }

    fn discard_download(&mut self) {
        if let Some(dir) = self.staging.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
        self.handoff = None;
        self.helper_staged = false;
        self.progress = 0.0;
        self.dirty = true;
    }

    fn accept_hint(&mut self, hint: String) {
        if !self.checks_enabled() {
            return;
        }
        let base = if self.version().is_empty() { CURRENT_VERSION.to_owned() } else { self.version().to_owned() };
        if !newer(&hint, &base) || !newer(&hint, &self.hint_version) {
            return;
        }
        self.hint_version = hint;
        self.hint_checks = 2;
        let since = self.last_check.map_or(HINT_THROTTLE, |t| t.elapsed());
        self.hint_due = Some(Instant::now() + HINT_THROTTLE.saturating_sub(since).max(Duration::from_millis(150)));
    }

    /// Runs on the UI thread every ~100 ms. Returns events for the app to act on.
    pub fn tick(&mut self) -> Vec<Event> {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Checked { manual, result } => self.apply_check(manual, result),
                Msg::Progress(p) => {
                    self.progress = p;
                    self.dirty = true;
                }
                Msg::Downloaded(Ok(())) => {
                    self.progress = 1.0;
                    self.set_state(State::Ready, "");
                    if self.auto_install() {
                        self.handle_verified_release();
                    }
                }
                Msg::Downloaded(Err(())) => {
                    self.discard_download();
                    self.set_state(State::Error, "The installer could not be downloaded and verified. Try again or open the releases page.");
                }
                Msg::Hint(v) => self.accept_hint(v),
                Msg::PushConnected => {
                    if self.checks_enabled() && self.last_check.map_or(true, |t| t.elapsed() >= Duration::from_secs(60)) {
                        self.check_release(false);
                    }
                }
                Msg::Ping => {}
            }
        }
        let now = Instant::now();
        if self.first_check_at.is_some_and(|t| now >= t) {
            self.first_check_at = None;
            self.check_release(false);
            if !self.push_started {
                self.push_started = true;
                let tx = self.tx.clone();
                std::thread::Builder::new().name("sb-release-push".into()).spawn(move || push_listener(tx)).ok();
            }
        }
        if self.next_periodic.is_some_and(|t| now >= t) {
            self.next_periodic = Some(now + CHECK_INTERVAL);
            self.check_release(false);
        }
        if self.hint_due.is_some_and(|t| now >= t) {
            if !self.checks_enabled() || self.hint_checks == 0 {
                self.hint_due = None;
            } else if self.busy() || self.check_in_flight {
                self.hint_due = Some(now + Duration::from_secs(3));
            } else {
                self.hint_checks -= 1;
                self.check_release(false);
                self.hint_due = (self.hint_checks > 0).then(|| now + Duration::from_secs(60));
            }
        }
        if self.reminder_due.is_some_and(|t| now >= t) {
            self.reminder_due = None;
            if self.automatic() {
                self.offered_version.clear();
                self.offer_release();
            }
        }
        self.watch_handoff();
        std::mem::take(&mut self.events)
    }

    pub fn status_text(&self) -> String {
        match self.state {
            State::Idle => "Not checked yet".into(),
            State::Checking => "Checking GitHub for updates…".into(),
            State::Current => "Super Booster is up to date".into(),
            State::Available => format!("Version {} is available", self.version()),
            State::Downloading => format!("Downloading {} · {}%", self.version(), (self.progress * 100.0).round()),
            State::Ready => format!("Version {} is downloaded and verified", self.version()),
            State::Installing => format!("Installing {}…", self.version()),
            State::Error => self.error.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release_json(tag: &str, digest: &str, size: u64) -> String {
        let v = tag.trim_start_matches('v');
        format!(
            r#"{{"tag_name":"{tag}","draft":false,"prerelease":false,"body":"notes","assets":[{{
            "name":"SuperBooster-{v}-windows-x64-setup.exe","state":"uploaded","size":{size},
            "digest":"sha256:{digest}",
            "browser_download_url":"https://github.com/4ls4mi/super-booster/releases/download/{tag}/SuperBooster-{v}-windows-x64-setup.exe"}}]}}"#
        )
    }

    #[test]
    fn versions() {
        assert!(newer("3.0.1", "3.0.0"));
        assert!(newer("10.0.0", "9.9.9"));
        assert!(!newer("3.0.0", "3.0.0"));
        assert!(!newer("3.0", "2.0.0"));
        assert!(!newer("03.0.0", "2.0.0"));
        assert!(!newer("3.0.0-beta", "2.0.0"));
    }

    #[test]
    fn parses_verified_release() {
        let digest = "ab".repeat(32);
        let (valid, r) = parse_release(release_json("v9.1.0", &digest, 5000).as_bytes(), "3.0.0");
        assert!(valid);
        let r = r.unwrap();
        assert_eq!(r.version, "9.1.0");
        assert_eq!(r.sha256, [0xab; 32]);

        let (valid, r) = parse_release(release_json("v1.0.0", &digest, 5000).as_bytes(), "3.0.0");
        assert!(valid && r.is_none(), "older release means up to date");

        let (valid, _) = parse_release(release_json("v9.1.0", "XYZ", 5000).as_bytes(), "3.0.0");
        assert!(!valid, "bad digest is rejected");
        let (valid, _) = parse_release(release_json("v9.1.0", &digest, 10).as_bytes(), "3.0.0");
        assert!(!valid, "tiny installer is rejected");
    }

    #[test]
    fn redirect_rules() {
        let ok = Url::parse("https://github.com/4ls4mi/super-booster/releases/download/v3.1.0/super-booster-update.json").unwrap();
        assert!(valid_manifest_redirect(&ok));
        let bad = Url::parse("https://evil.example/4ls4mi/super-booster/releases/download/v3.1.0/super-booster-update.json").unwrap();
        assert!(!valid_manifest_redirect(&bad));
        let http = Url::parse("http://release-assets.githubusercontent.com/x").unwrap();
        assert!(!valid_manifest_redirect(&http));
    }
}
