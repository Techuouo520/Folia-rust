// Signed desktop update checks, SHA-256 verified downloads, and in-place portable updates.

use std::collections::BTreeMap;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use folia_i18n::I18n;
use folia_store::UpdateSource;
use iced::futures::SinkExt as _;
use iced::widget::{column, container, row, space};
use iced::{Alignment, Element, Length, Task};
use lucide_static_svg::Icon;
use rayon::prelude::*;
use ring::digest::{Context, SHA256};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::Deserialize;

use crate::settings_kit::{self as kit, Group, Row, Tokens};
use crate::typeface::text;

pub const HOMEPAGE_URL: &str = "https://folia-rust.techuouo.com/";
pub const REPO_URL: &str = "https://github.com/Techuouo520/Folia-rust";
pub const UPSTREAM_URL: &str = "https://github.com/chthollyphile/folia-major";
pub const ANDROID_URL: &str = "https://github.com/Techuouo520/Folia-rust-android";
pub const LICENSE_URL: &str = "https://github.com/Techuouo520/Folia-rust/blob/main/LICENSE";
pub const DEFAULT_MANIFEST_URL: &str = "https://update.folia-rust.techuouo.com/desktop/stable/latest.json";
pub const GITHUB_MANIFEST_URL: &str = "https://github.com/Techuouo520/Folia-rust/releases/latest/download/latest.json";
const TECH_STACK: &str = "Rust · iced 0.14 · wgpu / WGSL · symphonia · cpal · QuickJS · Steam Audio";
const LICENSE_NAME: &str = "GNU Affero General Public License v3.0 (AGPL-3.0-only)";
const AUTO_CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_SIG_BYTES: usize = 1024;

// Ed25519 public key corresponding to the offline release signing key.
const PUBLIC_KEY: [u8; 32] = [
    0x32, 0x6d, 0xc7, 0x49, 0xba, 0xd7, 0x50, 0xe0, 0xae, 0xdb, 0xc3, 0x45, 0xe6, 0x5e, 0x38, 0xa0, 0x8e, 0xeb, 0x86,
    0x35, 0xb5, 0x30, 0x00, 0x1b, 0xb0, 0x85, 0xf7, 0x32, 0x44, 0x90, 0x42, 0x31,
];

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub version: String,
    #[serde(default)]
    pub published_at: String,
    #[serde(default)]
    pub notes: BTreeMap<String, String>,
    #[serde(default)]
    pub targets: BTreeMap<String, TargetArtifact>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct TargetArtifact {
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableUpdate {
    pub version: String,
    pub notes: BTreeMap<String, String>,
    pub artifact: Option<TargetArtifact>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    Restarted,
    OpenedFolder(PathBuf),
}

#[derive(Debug, Clone)]
pub enum Message {
    AutoCheck,
    Check,
    Checked(u64, bool, Result<Option<AvailableUpdate>, String>),
    Download,
    DownloadProgress { generation: u64, downloaded: u64, total: u64, speed_bps: u64 },
    Downloaded(u64, Result<PathBuf, String>),
    Install,
    InstallProgress { generation: u64, done: u64, total: u64 },
    Installed(u64, Result<ApplyOutcome, String>),
    Skip,
    OpenFolder,
    OpenUrl(&'static str),
    SetAutoCheck(bool),
    SetSource(UpdateSource),
}

#[derive(Debug, Clone, Default)]
pub enum Status {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(AvailableUpdate),
    Downloading {
        update: AvailableUpdate,
        downloaded: u64,
        total: u64,
        speed_bps: u64,
    },
    Ready {
        update: AvailableUpdate,
        path: PathBuf,
    },
    Installing {
        update: AvailableUpdate,
        done: u64,
        total: u64,
    },
    OpenedFolder(PathBuf),
    Error(String),
}

#[derive(Default)]
pub struct Updater {
    pub status: Status,
    generation: u64,
}

impl Updater {
    pub fn next_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    pub fn current_generation(&self) -> u64 {
        self.generation
    }
}

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub fn target_id() -> &'static str {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x64"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "windows-arm64"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-arm64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "macos-x64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-arm64"
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        "unknown"
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn should_auto_check(auto_enabled: bool, last_check: Option<u64>, now_secs: u64) -> bool {
    if !auto_enabled {
        return false;
    }
    last_check.is_none_or(|prev| now_secs.saturating_sub(prev) >= AUTO_CHECK_INTERVAL_SECS)
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64, bool)> {
    let trimmed = raw.trim().trim_start_matches('v');
    let (core, pre) = match trimmed.split_once('-') {
        Some((c, p)) => (c, !p.is_empty()),
        None => (trimmed, false),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, !pre))
}

/// Returns true when `candidate` is strictly newer than `current` under SemVer ordering.
pub fn is_newer(current: &str, candidate: &str) -> bool {
    let (Some(cur), Some(cand)) = (parse_semver(current), parse_semver(candidate)) else {
        return false;
    };
    cand > cur
}

pub fn verify_manifest_signature(payload: &[u8], sig_b64: &str, public_key: &[u8]) -> Result<(), String> {
    let sig = base64::engine::general_purpose::STANDARD
        .decode(sig_b64.trim())
        .map_err(|_| "invalid update signature encoding".to_owned())?;
    UnparsedPublicKey::new(&ED25519, public_key)
        .verify(payload, &sig)
        .map_err(|_| "update manifest signature verification failed".to_owned())
}

pub fn parse_manifest(payload: &[u8]) -> Result<Manifest, String> {
    serde_json::from_slice(payload).map_err(|err| format!("invalid update manifest: {err}"))
}

pub fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut ctx = Context::new(&SHA256);
    ctx.update(data);
    hex_lower(ctx.finish().as_ref())
}

/// Removes any leftover `.old` executable from a previous Windows in-place update.
pub fn cleanup_old_binary() {
    let Ok(exe) = std::env::current_exe() else { return };
    let old = old_binary_path(&exe);
    if !old.exists() {
        return;
    }
    if std::fs::remove_file(&old).is_ok() {
        return;
    }
    std::thread::spawn(move || {
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(150));
            if !old.exists() || std::fs::remove_file(&old).is_ok() {
                break;
            }
        }
    });
}

fn old_binary_path(exe: &Path) -> PathBuf {
    let mut name = exe.as_os_str().to_os_string();
    name.push(".old");
    PathBuf::from(name)
}

pub fn manifest_url_for(source: UpdateSource) -> String {
    if cfg!(debug_assertions)
        && let Ok(url) = std::env::var("FOLIA_UPDATE_URL")
        && !url.trim().is_empty()
    {
        return url;
    }
    match source {
        UpdateSource::Official => DEFAULT_MANIFEST_URL.to_owned(),
        UpdateSource::Github => GITHUB_MANIFEST_URL.to_owned(),
    }
}

fn check_https_url(url: &str) -> Result<(), String> {
    if url.starts_with("https://") || (cfg!(debug_assertions) && url.starts_with("http://127.0.0.1")) {
        Ok(())
    } else {
        Err("update URL must use HTTPS".to_owned())
    }
}

enum FetchOutcome {
    Ok(Vec<u8>),
    NotFound,
}

async fn fetch_bounded(client: &reqwest::Client, url: &str, max_bytes: usize) -> Result<FetchOutcome, String> {
    check_https_url(url)?;
    let mut resp = client.get(url).send().await.map_err(|err| format!("network error: {err}"))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(FetchOutcome::NotFound);
    }
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    if resp.content_length().is_some_and(|len| len as usize > max_bytes) {
        return Err("update metadata too large".to_owned());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|err| format!("network read error: {err}"))? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err("update metadata too large".to_owned());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(FetchOutcome::Ok(bytes))
}

pub fn check_task(generation: u64, manual: bool, source: UpdateSource) -> Task<crate::Message> {
    let url = manifest_url_for(source);
    Task::future(async move {
        let result = check_remote(&url, &PUBLIC_KEY).await;
        crate::Message::Updater(Message::Checked(generation, manual, result))
    })
}

pub async fn check_remote(url: &str, public_key: &[u8]) -> Result<Option<AvailableUpdate>, String> {
    let client = reqwest::Client::builder()
        .timeout(MANIFEST_TIMEOUT)
        .user_agent(format!("Folia/{}", current_version()))
        .build()
        .map_err(|err| format!("http client error: {err}"))?;
    let sig_url = format!("{url}.sig");
    let (manifest_res, sig_res) =
        tokio::join!(fetch_bounded(&client, url, MAX_MANIFEST_BYTES), fetch_bounded(&client, &sig_url, MAX_SIG_BYTES),);
    let payload = match manifest_res? {
        FetchOutcome::Ok(bytes) => bytes,
        FetchOutcome::NotFound => return Ok(None),
    };
    let sig_bytes = match sig_res? {
        FetchOutcome::Ok(bytes) => bytes,
        FetchOutcome::NotFound => return Err("HTTP 404".to_owned()),
    };
    let sig_text = std::str::from_utf8(&sig_bytes).map_err(|_| "invalid signature encoding".to_owned())?;
    verify_manifest_signature(&payload, sig_text, public_key)?;
    let manifest = parse_manifest(&payload)?;
    if !is_newer(current_version(), &manifest.version) {
        return Ok(None);
    }
    let artifact = manifest.targets.get(target_id()).cloned();
    Ok(Some(AvailableUpdate { version: manifest.version, notes: manifest.notes, artifact }))
}

pub fn download_task(generation: u64, update: AvailableUpdate, cache_dir: PathBuf) -> Task<crate::Message> {
    let stream = iced::stream::channel::<Message>(
        32,
        move |mut output: iced::futures::channel::mpsc::Sender<Message>| async move {
            let result = download_artifact(&update, &cache_dir, |downloaded, total, speed_bps| {
                let _ = output.try_send(Message::DownloadProgress { generation, downloaded, total, speed_bps });
            })
            .await;
            let _ = output.send(Message::Downloaded(generation, result)).await;
        },
    );
    Task::run(stream, crate::Message::Updater)
}

fn archive_ext(url: &str) -> &'static str {
    let lower = url.to_ascii_lowercase();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        "tar.gz"
    } else if lower.ends_with(".7z") {
        "7z"
    } else {
        "zip"
    }
}

async fn download_artifact(
    update: &AvailableUpdate,
    cache_dir: &Path,
    mut on_progress: impl FnMut(u64, u64, u64),
) -> Result<PathBuf, String> {
    let artifact = update.artifact.as_ref().ok_or_else(|| "no package for this platform".to_owned())?;
    check_https_url(&artifact.url)?;
    let ext = archive_ext(&artifact.url);
    let dir = cache_dir.join("updates");
    std::fs::create_dir_all(&dir).map_err(|err| format!("cannot create update directory: {err}"))?;
    let final_path = dir.join(format!("folia-v{}-{}.{ext}", update.version, target_id()));
    let part_path = dir.join(format!("folia-v{}-{}.{ext}.part", update.version, target_id()));
    let client = reqwest::Client::builder()
        .timeout(DOWNLOAD_TIMEOUT)
        .user_agent(format!("Folia/{}", current_version()))
        .build()
        .map_err(|err| format!("http client error: {err}"))?;
    let mut resp = client.get(&artifact.url).send().await.map_err(|err| format!("download failed: {err}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let total = resp.content_length().unwrap_or(artifact.size);
    let mut file = std::fs::File::create(&part_path).map_err(|err| format!("cannot create download file: {err}"))?;
    let mut hasher = Context::new(&SHA256);
    let mut downloaded: u64 = 0;
    let mut window_bytes: u64 = 0;
    let mut window_start = Instant::now();
    let mut speed_bps: u64 = 0;
    on_progress(0, total, 0);
    while let Some(chunk) = resp.chunk().await.map_err(|err| format!("download interrupted: {err}"))? {
        file.write_all(&chunk).map_err(|err| format!("write error: {err}"))?;
        hasher.update(&chunk);
        let len = chunk.len() as u64;
        downloaded = downloaded.saturating_add(len);
        window_bytes = window_bytes.saturating_add(len);
        let elapsed = window_start.elapsed();
        if elapsed >= Duration::from_millis(120) {
            let instant_bps = (window_bytes as f64 / elapsed.as_secs_f64()) as u64;
            speed_bps = if speed_bps == 0 { instant_bps } else { (speed_bps * 3 + instant_bps) / 4 };
            on_progress(downloaded, total, speed_bps);
            window_bytes = 0;
            window_start = Instant::now();
        }
    }
    on_progress(downloaded, total, speed_bps);
    drop(file);
    let actual = hex_lower(hasher.finish().as_ref());
    if !actual.eq_ignore_ascii_case(artifact.sha256.trim()) {
        let _ = std::fs::remove_file(&part_path);
        return Err("checksum mismatch".to_owned());
    }
    if final_path.exists() {
        let _ = std::fs::remove_file(&final_path);
    }
    std::fs::rename(&part_path, &final_path).map_err(|err| format!("cannot finalize download: {err}"))?;
    Ok(final_path)
}

pub fn install_task(generation: u64, archive: PathBuf, cache_dir: PathBuf, version: String) -> Task<crate::Message> {
    let stream = iced::stream::channel::<Message>(
        32,
        move |mut output: iced::futures::channel::mpsc::Sender<Message>| async move {
            let tx = std::sync::Mutex::new(output.clone());
            let result = tokio::task::spawn_blocking(move || {
                apply_portable_update(&archive, &cache_dir, &version, move |done, total| {
                    if let Ok(mut sender) = tx.lock() {
                        let _ = sender.try_send(Message::InstallProgress { generation, done, total });
                    }
                })
            })
            .await
            .map_err(|err| format!("update task failed: {err}"))
            .and_then(|res| res);
            let _ = output.send(Message::Installed(generation, result)).await;
        },
    );
    Task::run(stream, crate::Message::Updater)
}

fn dir_writable(dir: &Path) -> bool {
    let probe = dir.join(".folia-update-write-test");
    if std::fs::write(&probe, b"ok").is_ok() {
        let _ = std::fs::remove_file(&probe);
        true
    } else {
        false
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn find_extracted_root(stage: &Path, exe_name: &str) -> Option<PathBuf> {
    if stage.join(exe_name).is_file() {
        return Some(stage.to_path_buf());
    }
    let entries = std::fs::read_dir(stage).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && path.join(exe_name).is_file() {
            return Some(path);
        }
    }
    None
}

const EXTRACT_BUF_BYTES: usize = 256 * 1024;

fn safe_relative_path(raw: &Path) -> Result<PathBuf, String> {
    let mut clean = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("unsafe archive path: {}", raw.display()));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err("empty archive entry path".to_owned());
    }
    Ok(clean)
}

#[cfg(unix)]
fn apply_unix_exec(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    if mode & 0o111 != 0 {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
    }
}

#[cfg(not(unix))]
fn apply_unix_exec(_path: &Path, _mode: u32) {}

struct ProgressTracker {
    done: AtomicU64,
    total: u64,
    last_emit: std::sync::Mutex<Instant>,
    emit: Box<dyn Fn(u64, u64) + Send + Sync>,
}

impl ProgressTracker {
    fn new(total: u64, emit: impl Fn(u64, u64) + Send + Sync + 'static) -> Arc<Self> {
        let tracker = Arc::new(Self {
            done: AtomicU64::new(0),
            total,
            last_emit: std::sync::Mutex::new(Instant::now() - Duration::from_secs(1)),
            emit: Box::new(emit),
        });
        (tracker.emit)(0, total);
        tracker
    }

    fn add(&self, delta: u64) {
        let done = self.done.fetch_add(delta, Ordering::Relaxed).saturating_add(delta);
        if let Ok(mut last) = self.last_emit.try_lock()
            && last.elapsed() >= Duration::from_millis(80)
        {
            *last = Instant::now();
            (self.emit)(done.min(self.total.max(done)), self.total);
        }
    }

    fn finish(&self) {
        let done = self.done.load(Ordering::Relaxed);
        (self.emit)(self.total.max(done), self.total.max(done));
    }
}

struct ProgressWriter<W> {
    inner: W,
    tracker: Arc<ProgressTracker>,
}

impl<W: Write> Write for ProgressWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.tracker.add(written as u64);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct ProgressReader<R> {
    inner: R,
    tracker: Arc<ProgressTracker>,
}

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let count = self.inner.read(buf)?;
        self.tracker.add(count as u64);
        Ok(count)
    }
}

fn extract_zip(
    archive_path: &Path,
    dest: &Path,
    emit: impl Fn(u64, u64) + Send + Sync + 'static,
) -> Result<(), String> {
    let file = std::fs::File::open(archive_path).map_err(|err| format!("open zip failed: {err}"))?;
    let mut reader = zip::ZipArchive::new(BufReader::with_capacity(EXTRACT_BUF_BYTES, file))
        .map_err(|err| format!("invalid zip archive: {err}"))?;
    let mut files = Vec::new();
    let mut total_bytes: u64 = 0;
    for index in 0..reader.len() {
        let entry = reader.by_index_raw(index).map_err(|err| format!("read zip entry failed: {err}"))?;
        let Some(rel) = entry.enclosed_name() else {
            return Err("unsafe zip entry path".to_owned());
        };
        let out_path = dest.join(&rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out_path).map_err(|err| format!("create dir failed: {err}"))?;
        } else {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent).map_err(|err| format!("create dir failed: {err}"))?;
            }
            total_bytes = total_bytes.saturating_add(entry.size());
            files.push((index, out_path, entry.unix_mode().unwrap_or(0)));
        }
    }
    drop(reader);

    let tracker = ProgressTracker::new(total_bytes, emit);
    files.into_par_iter().try_for_each(|(index, out_path, mode)| -> Result<(), String> {
        let file = std::fs::File::open(archive_path).map_err(|err| format!("open zip failed: {err}"))?;
        let mut reader = zip::ZipArchive::new(BufReader::with_capacity(EXTRACT_BUF_BYTES, file))
            .map_err(|err| format!("invalid zip archive: {err}"))?;
        let mut entry = reader.by_index(index).map_err(|err| format!("extract zip entry failed: {err}"))?;
        let out = std::fs::File::create(&out_path).map_err(|err| format!("create file failed: {err}"))?;
        let mut writer =
            ProgressWriter { inner: BufWriter::with_capacity(EXTRACT_BUF_BYTES, out), tracker: tracker.clone() };
        std::io::copy(&mut entry, &mut writer).map_err(|err| format!("write zip entry failed: {err}"))?;
        writer.flush().map_err(|err| format!("flush zip entry failed: {err}"))?;
        apply_unix_exec(&out_path, mode);
        Ok(())
    })?;
    tracker.finish();
    Ok(())
}

fn extract_tar_gz(
    archive_path: &Path,
    dest: &Path,
    emit: impl Fn(u64, u64) + Send + Sync + 'static,
) -> Result<(), String> {
    let file = std::fs::File::open(archive_path).map_err(|err| format!("open tar.gz failed: {err}"))?;
    let total_bytes = file.metadata().map_or(0, |meta| meta.len());
    let tracker = ProgressTracker::new(total_bytes, emit);
    let counted = ProgressReader { inner: file, tracker: tracker.clone() };
    let gz = flate2::read::GzDecoder::new(BufReader::with_capacity(EXTRACT_BUF_BYTES, counted));
    let mut archive = tar::Archive::new(gz);
    let entries = archive.entries().map_err(|err| format!("read tar.gz failed: {err}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|err| format!("read tar entry failed: {err}"))?;
        let kind = entry.header().entry_type();
        if kind.is_symlink() || kind.is_hard_link() {
            continue;
        }
        let raw_path = entry.path().map_err(|err| format!("invalid tar path: {err}"))?;
        let rel = safe_relative_path(&raw_path)?;
        let out_path = dest.join(rel);
        if kind.is_dir() {
            std::fs::create_dir_all(&out_path).map_err(|err| format!("create dir failed: {err}"))?;
        } else if kind.is_file() {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent).map_err(|err| format!("create dir failed: {err}"))?;
            }
            let mode = entry.header().mode().unwrap_or(0);
            let out = std::fs::File::create(&out_path).map_err(|err| format!("create file failed: {err}"))?;
            let mut writer = BufWriter::with_capacity(EXTRACT_BUF_BYTES, out);
            std::io::copy(&mut entry, &mut writer).map_err(|err| format!("write tar entry failed: {err}"))?;
            writer.flush().map_err(|err| format!("flush tar entry failed: {err}"))?;
            apply_unix_exec(&out_path, mode);
        }
    }
    tracker.finish();
    Ok(())
}

fn extract_7z(archive_path: &Path, dest: &Path, emit: impl Fn(u64, u64) + Send + Sync + 'static) -> Result<(), String> {
    let mut reader = sevenz_rust2::ArchiveReader::open(archive_path, sevenz_rust2::Password::empty())
        .map_err(|err| format!("open 7z failed: {err}"))?;
    let total_bytes: u64 = reader.archive().files.iter().map(|entry| entry.size).sum();
    let tracker = ProgressTracker::new(total_bytes, emit);
    let map_io = |err| sevenz_rust2::Error::Io(err, "".into());
    reader
        .for_each_entries(|entry, stream| {
            let rel = match safe_relative_path(Path::new(entry.name())) {
                Ok(path) => path,
                Err(msg) => return Err(sevenz_rust2::Error::Other(msg.into())),
            };
            let out_path = dest.join(rel);
            if entry.is_directory() {
                std::fs::create_dir_all(&out_path).map_err(map_io)?;
                return Ok(true);
            }
            if !entry.has_stream() {
                return Ok(true);
            }
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent).map_err(map_io)?;
            }
            let out = std::fs::File::create(&out_path).map_err(map_io)?;
            let mut writer =
                ProgressWriter { inner: BufWriter::with_capacity(EXTRACT_BUF_BYTES, out), tracker: tracker.clone() };
            std::io::copy(stream, &mut writer).map_err(map_io)?;
            writer.flush().map_err(map_io)?;
            Ok(true)
        })
        .map_err(|err| format!("extract 7z failed: {err}"))?;
    tracker.finish();
    Ok(())
}

/// Extracts a `.zip`, `.tar.gz`, or `.7z` update archive in-process without external tools.
pub fn extract_archive(archive: &Path, dest: &Path) -> Result<(), String> {
    extract_archive_with_progress(archive, dest, |_, _| {})
}

fn extract_archive_with_progress(
    archive: &Path,
    dest: &Path,
    emit: impl Fn(u64, u64) + Send + Sync + 'static,
) -> Result<(), String> {
    let name = archive.file_name().and_then(std::ffi::OsStr::to_str).unwrap_or_default().to_ascii_lowercase();
    if name.ends_with(".7z") {
        extract_7z(archive, dest, emit)
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        extract_tar_gz(archive, dest, emit)
    } else {
        extract_zip(archive, dest, emit)
    }
}

fn apply_portable_update(
    archive: &Path,
    cache_dir: &Path,
    version: &str,
    on_progress: impl Fn(u64, u64) + Send + Sync + 'static,
) -> Result<ApplyOutcome, String> {
    let updates_dir = cache_dir.join("updates");
    let exe = std::env::current_exe().map_err(|err| format!("cannot locate executable: {err}"))?;
    let Some(install_dir) = exe.parent() else {
        return open_folder_fallback(&updates_dir);
    };
    if !dir_writable(install_dir) {
        return open_folder_fallback(&updates_dir);
    }
    let stage = updates_dir.join(format!("stage-{version}"));
    if stage.exists() {
        let _ = std::fs::remove_dir_all(&stage);
    }
    std::fs::create_dir_all(&stage).map_err(|err| format!("cannot create staging directory: {err}"))?;
    if let Err(err) = extract_archive_with_progress(archive, &stage, on_progress) {
        tracing::warn!(%err, "in-process update archive extraction failed");
        let _ = std::fs::remove_dir_all(&stage);
        return open_folder_fallback(&updates_dir);
    }
    let exe_name = if cfg!(windows) { "folia.exe" } else { "folia" };
    let Some(root) = find_extracted_root(&stage, exe_name) else {
        let _ = std::fs::remove_dir_all(&stage);
        return open_folder_fallback(&updates_dir);
    };
    let new_exe = root.join(exe_name);
    let old_exe = old_binary_path(&exe);
    if old_exe.exists() {
        let _ = std::fs::remove_file(&old_exe);
    }
    std::fs::rename(&exe, &old_exe).map_err(|err| format!("cannot swap executable: {err}"))?;
    if let Err(err) = std::fs::copy(&new_exe, &exe) {
        let _ = std::fs::rename(&old_exe, &exe);
        return Err(format!("cannot install new executable: {err}"));
    }
    apply_unix_exec(&exe, 0o755);
    let new_assets = root.join("assets");
    if new_assets.is_dir() {
        let _ = copy_dir_recursive(&new_assets, &install_dir.join("assets"));
    }
    let _ = std::fs::remove_dir_all(&stage);
    let _ = std::fs::remove_file(archive);
    std::process::Command::new(&exe).spawn().map_err(|err| format!("failed to launch updated app: {err}"))?;
    Ok(ApplyOutcome::Restarted)
}

fn open_folder_fallback(dir: &Path) -> Result<ApplyOutcome, String> {
    let _ = open::that(dir);
    Ok(ApplyOutcome::OpenedFolder(dir.to_path_buf()))
}

fn umsg(message: Message) -> crate::Message {
    crate::Message::Updater(message)
}

fn pick_notes<'a>(notes: &'a BTreeMap<String, String>, i18n: &I18n) -> Option<&'a str> {
    let code = i18n.language().code();
    notes
        .get(code)
        .or_else(|| notes.get("zh-CN"))
        .or_else(|| notes.get("en"))
        .or_else(|| notes.values().next())
        .map(String::as_str)
        .filter(|text| !text.trim().is_empty())
}

/// Renders the Settings -> Advanced -> About section.
pub fn settings_groups<'a>(
    i18n: &'a I18n,
    tokens: Tokens,
    updater: &'a Updater,
    auto_check: bool,
    source: UpdateSource,
) -> Vec<Group<'a, crate::Message>> {
    let version_label = format!("Folia-rust v{}", current_version());
    let (status_line, controls, notes) = update_row_parts(i18n, tokens, updater);

    let badges =
        row![meta_badge(tokens, target_id()), meta_badge(tokens, "Rust + wgpu"), meta_badge(tokens, "AGPL-3.0"),]
            .spacing(6)
            .align_y(Alignment::Center);

    let mut hero_below = column![badges, text(status_line).size(12.0).color(tokens.t2)].spacing(8);
    if let Some(notes_el) = notes {
        hero_below = hero_below.push(notes_el);
    }

    let source_options = vec![
        (UpdateSource::Official, i18n.t("options.updateSourceOfficial").to_owned()),
        (UpdateSource::Github, i18n.t("options.updateSourceGithub").to_owned()),
    ];

    let overview_rows = vec![
        Row {
            note: None,
            label: version_label,
            hint: None,
            control: controls,
            below: Some(hero_below.into()),
            sub: false,
        },
        Row {
            note: None,
            label: i18n.t("options.updateSource").to_owned(),
            hint: Some(i18n.t("options.updateSourceDesc").to_owned()),
            control: kit::segmented(tokens, source_options, source, None, |next| umsg(Message::SetSource(next))),
            below: None,
            sub: false,
        },
        Row {
            note: None,
            label: i18n.t("options.autoCheckUpdates").to_owned(),
            hint: Some(i18n.t("options.autoCheckUpdatesDesc").to_owned()),
            control: kit::toggle(tokens, if auto_check { 1.0 } else { 0.0 }, umsg(Message::SetAutoCheck(!auto_check))),
            below: None,
            sub: false,
        },
    ];

    let credits_rows = vec![
        link_row(
            tokens,
            i18n.t("options.aboutAuthor"),
            i18n.t("options.aboutAuthorDesc"),
            i18n.t("options.aboutRepository"),
            REPO_URL,
        ),
        link_row(
            tokens,
            i18n.t("options.aboutUpstream"),
            i18n.t("options.aboutUpstreamDesc"),
            i18n.t("options.aboutOpenHomepage"),
            UPSTREAM_URL,
        ),
        link_row(
            tokens,
            i18n.t("options.aboutAndroid"),
            i18n.t("options.aboutAndroidDesc"),
            i18n.t("options.aboutOpenHomepage"),
            ANDROID_URL,
        ),
    ];

    let project_rows = vec![
        link_row(
            tokens,
            i18n.t("options.aboutHomepage"),
            HOMEPAGE_URL,
            i18n.t("options.aboutOpenHomepage"),
            HOMEPAGE_URL,
        ),
        Row {
            note: None,
            label: i18n.t("options.aboutTechStack").to_owned(),
            hint: Some(TECH_STACK.to_owned()),
            control: space().width(0).into(),
            below: None,
            sub: false,
        },
        link_row(tokens, i18n.t("options.aboutLicense"), LICENSE_NAME, i18n.t("options.aboutViewLicense"), LICENSE_URL),
    ];

    vec![
        Group { title: i18n.t("options.settingsPageAbout").to_owned(), bare: true, rows: overview_rows, foot: None },
        Group { title: i18n.t("options.aboutCreditsGroup").to_owned(), bare: false, rows: credits_rows, foot: None },
        Group {
            title: i18n.t("options.aboutProjectGroup").to_owned(),
            bare: false,
            rows: project_rows,
            foot: Some(i18n.t("options.aboutFooter").to_owned()),
        },
    ]
}

fn update_row_parts<'a>(
    i18n: &'a I18n,
    tokens: Tokens,
    updater: &'a Updater,
) -> (String, Element<'a, crate::Message>, Option<Element<'a, crate::Message>>) {
    match &updater.status {
        Status::Idle => (
            i18n.t("options.updateIdleHint").to_owned(),
            kit::action_button(
                tokens,
                i18n.t("options.checkUpdates"),
                Some(Icon::RefreshCw),
                false,
                Some(umsg(Message::Check)),
            ),
            None,
        ),
        Status::Checking => (
            i18n.t("options.updateChecking").to_owned(),
            kit::action_button(tokens, i18n.t("options.updateChecking"), Some(Icon::RefreshCw), false, None),
            None,
        ),
        Status::UpToDate => (
            i18n.t("options.updateUpToDate").to_owned(),
            kit::action_button(
                tokens,
                i18n.t("options.checkUpdates"),
                Some(Icon::RefreshCw),
                false,
                Some(umsg(Message::Check)),
            ),
            None,
        ),
        Status::Available(update) => {
            let title = i18n.format("options.updateAvailable", &[("version", &update.version)]);
            let notes = pick_notes(&update.notes, i18n).map(|body| notes_box(tokens, body));
            let mut btns = row![].spacing(8).align_y(Alignment::Center);
            if update.artifact.is_some() {
                btns = btns.push(kit::action_button(
                    tokens,
                    i18n.t("options.updateDownload"),
                    Some(Icon::Download),
                    true,
                    Some(umsg(Message::Download)),
                ));
            } else {
                btns = btns.push(kit::action_button(
                    tokens,
                    i18n.t("options.aboutHomepage"),
                    Some(Icon::ExternalLink),
                    true,
                    Some(umsg(Message::OpenUrl(HOMEPAGE_URL))),
                ));
            }
            btns = btns.push(kit::action_button(
                tokens,
                i18n.t("options.updateSkip"),
                None,
                false,
                Some(umsg(Message::Skip)),
            ));
            (title, btns.into(), notes)
        }
        Status::Downloading { update, downloaded, total, speed_bps } => {
            let title = i18n.format("options.updateDownloading", &[("version", &update.version)]);
            let progress = download_progress_box(tokens, *downloaded, *total, *speed_bps);
            let below = match pick_notes(&update.notes, i18n) {
                Some(body) => column![progress, notes_box(tokens, body)].spacing(8).into(),
                None => progress,
            };
            (
                title,
                kit::action_button(tokens, i18n.t("options.updateDownloadingBtn"), Some(Icon::Download), true, None),
                Some(below),
            )
        }
        Status::Ready { update, .. } => {
            let title = i18n.format("options.updateReady", &[("version", &update.version)]);
            let notes = pick_notes(&update.notes, i18n).map(|body| notes_box(tokens, body));
            let btns = row![
                kit::action_button(
                    tokens,
                    i18n.t("options.updateInstallRestart"),
                    Some(Icon::RotateCw),
                    true,
                    Some(umsg(Message::Install)),
                ),
                kit::action_button(
                    tokens,
                    i18n.t("options.updateOpenFolder"),
                    Some(Icon::FolderOpen),
                    false,
                    Some(umsg(Message::OpenFolder)),
                ),
            ]
            .spacing(8)
            .align_y(Alignment::Center);
            (title, btns.into(), notes)
        }
        Status::Installing { update, done, total } => (
            i18n.format("options.updateInstalling", &[("version", &update.version)]),
            kit::action_button(tokens, i18n.t("options.updateInstallingBtn"), Some(Icon::RotateCw), true, None),
            Some(extract_progress_box(tokens, *done, *total)),
        ),
        Status::OpenedFolder(dir) => (
            format!("{} ({})", i18n.t("options.updateManualReplace"), dir.display()),
            kit::action_button(
                tokens,
                i18n.t("options.updateOpenFolder"),
                Some(Icon::FolderOpen),
                false,
                Some(umsg(Message::OpenFolder)),
            ),
            None,
        ),
        Status::Error(err) => (
            format!("{}: {err}", i18n.t("options.updateFailed")),
            kit::action_button(
                tokens,
                i18n.t("options.checkUpdates"),
                Some(Icon::RefreshCw),
                false,
                Some(umsg(Message::Check)),
            ),
            None,
        ),
    }
}

fn link_row<'a>(
    tokens: Tokens,
    label: &str,
    hint: &str,
    action_label: &'a str,
    url: &'static str,
) -> Row<'a, crate::Message> {
    Row {
        note: None,
        label: label.to_owned(),
        hint: Some(hint.to_owned()),
        control: kit::action_button(
            tokens,
            action_label,
            Some(Icon::ExternalLink),
            false,
            Some(umsg(Message::OpenUrl(url))),
        ),
        below: None,
        sub: false,
    }
}

fn meta_badge<'a>(tokens: Tokens, label: &'a str) -> Element<'a, crate::Message> {
    container(text(label).size(11.0).color(tokens.t2))
        .padding([3, 8])
        .style(move |_| kit::rounded(tokens.fill, 6.0))
        .into()
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

fn progress_bar<'a>(tokens: Tokens, fraction: f32) -> Element<'a, crate::Message> {
    let pct = (fraction.clamp(0.0, 1.0) * 1000.0).round() as u16;
    let bar = if pct == 0 {
        row![space().width(Length::Fill).height(6)]
    } else if pct >= 1000 {
        row![container(space().width(Length::Fill).height(6)).style(move |_| kit::rounded(tokens.accent, 3.0))]
    } else {
        row![
            container(space().width(Length::Fill).height(6))
                .width(Length::FillPortion(pct))
                .style(move |_| kit::rounded(tokens.accent, 3.0)),
            space().width(Length::FillPortion(1000 - pct)).height(6),
        ]
    };
    container(bar).width(Length::Fill).height(6).style(move |_| kit::rounded(tokens.track, 3.0)).into()
}

fn download_progress_box<'a>(
    tokens: Tokens,
    downloaded: u64,
    total: u64,
    speed_bps: u64,
) -> Element<'a, crate::Message> {
    let fraction = if total > 0 { (downloaded as f32 / total as f32).clamp(0.0, 1.0) } else { 0.0 };
    let speed = format!("{}/s", format_bytes(speed_bps));
    let detail = if total > 0 {
        let pct = (fraction * 100.0).round() as u32;
        format!("{} / {} · {speed} · {pct}%", format_bytes(downloaded), format_bytes(total))
    } else {
        format!("{} · {speed}", format_bytes(downloaded))
    };
    column![progress_bar(tokens, fraction), text(detail).size(12.0).color(tokens.t2)].spacing(6).into()
}

fn extract_progress_box<'a>(tokens: Tokens, done: u64, total: u64) -> Element<'a, crate::Message> {
    let fraction = if total > 0 { (done as f32 / total as f32).clamp(0.0, 1.0) } else { 0.0 };
    let detail = if total > 0 {
        let pct = (fraction * 100.0).round() as u32;
        format!("{} / {} · {pct}%", format_bytes(done), format_bytes(total))
    } else {
        format_bytes(done)
    };
    column![progress_bar(tokens, fraction), text(detail).size(12.0).color(tokens.t2)].spacing(6).into()
}

fn notes_box<'a>(tokens: Tokens, body: &'a str) -> Element<'a, crate::Message> {
    container(column![text(body).size(12.5).color(tokens.t2)].spacing(4))
        .width(Length::Fill)
        .padding([10, 12])
        .style(move |_| kit::rounded(tokens.fill, 8.0))
        .into()
}
