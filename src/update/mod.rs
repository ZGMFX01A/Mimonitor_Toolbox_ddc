//! 基于 Ed25519 签名与 SHA-256 校验的便携单 EXE 自动更新引擎。
//! 网络传输（network）、周期调度（schedule）与安全替换（swap）相互解耦。
pub mod network;
pub mod schedule;

use ed25519_dalek::{Signature, VerifyingKey};
use parking_lot::Mutex;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
};

pub use network::{normalize_mirror_prefix, DEFAULT_MIRROR};

const REPO: &str = "ZGMFX01A/Mimonitor_Toolbox_ddc";
const ROOT: &str = "https://github.com/ZGMFX01A/Mimonitor_Toolbox_ddc/releases";
const LATEST: &str =
    "https://api.github.com/repos/ZGMFX01A/Mimonitor_Toolbox_ddc/releases/latest";
const RELEASE_BY_TAG_PREFIX: &str =
    "https://api.github.com/repos/ZGMFX01A/Mimonitor_Toolbox_ddc/releases/tags/v";
const ASSET_NAME: &str = "MimonitorToolbox.exe";
const NOTES_FILE_LIMIT: u64 = 256 * 1024;
/// 最大允许的可执行文件体积（128 MB，覆盖单 EXE 内嵌工具集）
const MAX_EXE_SIZE: u64 = 128 * 1024 * 1024;

/// 编译期注入的 Ed25519 更新验签公钥（64 位十六进制）
pub(crate) const KEY: Option<&str> = option_env!("MIMONITOR_UPDATE_PUBLIC_KEY");

fn asset_url(version: &str) -> String {
    format!("{ROOT}/download/v{version}/{ASSET_NAME}")
}

pub fn release_page_url(version: &str) -> String {
    format!("{ROOT}/tag/v{version}")
}

pub fn repo_releases_url() -> String {
    format!("https://github.com/{REPO}/releases")
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Failure {
    Check,
    Download,
    Install,
    Handoff,
    Unavailable,
    AutomaticInstallPaused,
}

impl Failure {
    pub fn label(self) -> &'static str {
        match self {
            Failure::Check => "检查更新失败，请检查网络或镜像设置后重试",
            Failure::Download => "下载更新未完成，点击重试将从断点续传",
            Failure::Install => "安装预检未通过，已保留当前版本",
            Failure::Handoff => "无法启动更新替换程序，已保留当前版本",
            Failure::Unavailable => "当前构建未内置签名验证公钥，无法启用在线自动更新",
            Failure::AutomaticInstallPaused => "该版本上次自动安装未成功，已暂停自动安装（可手动重试）",
        }
    }
}

#[derive(Default, Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Status {
    #[default]
    Idle,
    Checking,
    Current,
    Available(String),
    Downloading(u64, u64),
    Ready(String),
    Cancelled,
    Error(Failure),
}

#[derive(Default, Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledReleaseNotes {
    pub version: String,
    #[serde(default)]
    pub notes_zh: String,
    #[serde(default)]
    pub notes_en: String,
}

impl InstalledReleaseNotes {
    pub fn has_content(&self) -> bool {
        !self.notes_zh.trim().is_empty() || !self.notes_en.trim().is_empty()
    }

    pub fn display_text(&self) -> &str {
        if !self.notes_zh.trim().is_empty() {
            &self.notes_zh
        } else {
            &self.notes_en
        }
    }
}

/// 跨进程同步给 UI 界面的只读更新状态快照
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateSnapshot {
    pub current_version: String,
    pub status: Status,
    pub release_size: u64,
    pub bytes_per_sec: u64,
    pub release_notes: String,
    pub release_notes_en: String,
    pub installed_release_notes: Option<InstalledReleaseNotes>,
    pub error_detail: Option<String>,
    pub key_configured: bool,
}

impl Default for UpdateSnapshot {
    fn default() -> Self {
        Self {
            current_version: env!("APP_VERSION").to_string(),
            status: Status::Idle,
            release_size: 0,
            bytes_per_sec: 0,
            release_notes: String::new(),
            release_notes_en: String::new(),
            installed_release_notes: None,
            error_detail: None,
            key_configured: KEY.is_some(),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Envelope {
    pub manifest: String,
    pub signature: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub version: String,
    pub size: u64,
    pub sha256: String,
    pub target: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub notes_en: String,
}

const MANIFEST_MARKERS: &[&str] = &[
    "<!-- mimonitor-update-manifest\n",
    "<!-- gpui-update-manifest\n",
];

fn release_envelope(data: &[u8]) -> Result<Vec<u8>, String> {
    #[derive(Deserialize)]
    struct Release {
        body: Option<String>,
    }
    let release: Release = serde_json::from_slice(data).map_err(|e| e.to_string())?;
    let body = release.body.unwrap_or_default().replace("\r\n", "\n");
    let content = MANIFEST_MARKERS
        .iter()
        .find_map(|marker| body.split_once(marker).map(|(_, rest)| rest))
        .ok_or("该 Release 不包含签名更新清单元数据")?;
    let (envelope, _) = content
        .split_once("\n-->")
        .ok_or("签名更新清单注释不完整")?;
    if envelope.len() > 65536 {
        return Err("更新清单体积超限".into());
    }
    Ok(envelope.as_bytes().to_vec())
}

/// 严格验证 Ed25519 签名、目标平台、体积上限、SHA-256 编码以及版本号不得降级
pub(crate) fn validate(e: &Envelope, key: &str, current: &str) -> Result<Manifest, String> {
    let pk: [u8; 32] = hex::decode(key.trim())
        .map_err(|_| "无效的更新验证公钥编码")?
        .try_into()
        .map_err(|_| "更新验证公钥长度无效")?;
    let sig = Signature::from_slice(
        &hex::decode(e.signature.trim()).map_err(|_| "无效的更新签名编码")?,
    )
    .map_err(|_| "更新签名长度无效")?;
    VerifyingKey::from_bytes(&pk)
        .map_err(|_| "无效的 Ed25519 公钥")?
        .verify_strict(e.manifest.as_bytes(), &sig)
        .map_err(|_| "更新清单 Ed25519 签名校验失败")?;
    let m: Manifest = serde_json::from_str(&e.manifest).map_err(|_| "签名清单 JSON 解析失败")?;
    let v = Version::parse(&m.version).map_err(|_| "签名清单版本号非法")?;
    let base = Version::parse(current).map_err(|_| "当前应用版本号非法")?;
    if v < base
        || m.target != "x86_64-pc-windows-msvc"
        || m.size == 0
        || m.size > MAX_EXE_SIZE
        || hex::decode(&m.sha256).map_or(true, |b| b.len() != 32)
        || !v.pre.is_empty()
        || !v.build.is_empty()
    {
        return Err("发布版本不兼容或清单字段非法".into());
    }
    Ok(m)
}

fn verify_bytes(
    mut r: impl Read,
    mut w: impl Write,
    m: &Manifest,
    cancel: &AtomicBool,
    progress: impl Fn(u64),
) -> Result<(), String> {
    let mut h = Sha256::new();
    let mut n = 0u64;
    let mut b = [0u8; 65536];
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        let a = r.read(&mut b).map_err(|e| e.to_string())?;
        if a == 0 {
            break;
        }
        n += a as u64;
        if n > m.size {
            return Err("更新文件超出签名大小".into());
        }
        h.update(&b[..a]);
        w.write_all(&b[..a]).map_err(|e| e.to_string())?;
        progress(n);
    }
    if n != m.size || !hex::encode(h.finalize()).eq_ignore_ascii_case(&m.sha256) {
        return Err("更新文件大小或 SHA-256 校验失败".into());
    }
    Ok(())
}

pub(crate) fn updates_base_dir() -> Result<PathBuf, String> {
    Ok(crate::config::get_app_data_dir().join("updates"))
}

pub(crate) fn verified(p: &Path, m: &Manifest) -> Result<(), String> {
    verify_bytes(
        fs::File::open(p).map_err(|e| e.to_string())?,
        std::io::sink(),
        m,
        &AtomicBool::new(false),
        |_| {},
    )
}

fn signed_release(data: &[u8], key: &str, current: &str) -> Result<(Manifest, Vec<u8>), String> {
    let envelope = release_envelope(data)?;
    let e: Envelope = serde_json::from_slice(&envelope).map_err(|e| e.to_string())?;
    let manifest = validate(&e, key, current)?;
    let release: serde_json::Value = serde_json::from_slice(data).map_err(|e| e.to_string())?;
    if release["tag_name"].as_str() != Some(&format!("v{}", manifest.version))
        || release["draft"].as_bool() == Some(true)
        || release["prerelease"].as_bool() == Some(true)
    {
        return Err("GitHub Release 标签与签名清单身份不一致".into());
    }
    Ok((manifest, envelope))
}

fn is_placeholder_notes(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.is_empty()
        || trimmed == "详情请查看该版本的发布说明。"
        || trimmed == "See the release notes for details."
}

fn clean_notes_section(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    let mut start = 0;
    let mut end = lines.len();
    while start < end && (lines[start].trim().is_empty() || lines[start].trim() == "---") {
        start += 1;
    }
    while end > start && (lines[end - 1].trim().is_empty() || lines[end - 1].trim() == "---") {
        end -= 1;
    }
    lines[start..end].join("\n").trim().to_string()
}

fn strip_manifest_comment(body: &str) -> String {
    let normalized = body.replace("\r\n", "\n");
    for marker in MANIFEST_MARKERS {
        if let Some((before, rest)) = normalized.split_once(marker) {
            if let Some((_, after)) = rest.split_once("\n-->") {
                return format!("{before}{after}");
            }
        }
    }
    normalized
}

/// 从 GitHub Release 正文中解析中英双语发布说明，剥离更新清单注释并处理缺省回退
pub(crate) fn extract_release_notes(
    body: &str,
    fallback_zh: &str,
    fallback_en: &str,
) -> (String, String) {
    let stripped = strip_manifest_comment(body);
    let mut zh_buf = Vec::new();
    let mut en_buf = Vec::new();
    enum LangSection {
        None,
        Zh,
        En,
    }
    let mut current = LangSection::None;
    let mut saw_marker = false;
    for line in stripped.lines() {
        let trimmed = line.trim();
        if trimmed == "<!-- lang:zh -->" {
            current = LangSection::Zh;
            saw_marker = true;
            continue;
        }
        if trimmed == "<!-- lang:en -->" {
            current = LangSection::En;
            saw_marker = true;
            continue;
        }
        match current {
            LangSection::Zh => zh_buf.push(line),
            LangSection::En => en_buf.push(line),
            LangSection::None => {}
        }
    }
    let mut zh = if saw_marker {
        clean_notes_section(&zh_buf.join("\n"))
    } else {
        clean_notes_section(&stripped)
    };
    let mut en = if saw_marker {
        clean_notes_section(&en_buf.join("\n"))
    } else {
        zh.clone()
    };
    if is_placeholder_notes(&zh) {
        zh.clear();
    }
    if is_placeholder_notes(&en) {
        en.clear();
    }
    if zh.is_empty() && !is_placeholder_notes(fallback_zh) {
        zh = clean_notes_section(fallback_zh);
    }
    if en.is_empty() && !is_placeholder_notes(fallback_en) {
        en = clean_notes_section(fallback_en);
    }
    if zh.is_empty() && !en.is_empty() {
        zh = en.clone();
    }
    if en.is_empty() && !zh.is_empty() {
        en = zh.clone();
    }
    (zh, en)
}

fn signed_release_with_notes(
    data: &[u8],
    key: &str,
    current: &str,
) -> Result<(Manifest, Vec<u8>, String, String), String> {
    let (manifest, envelope) = signed_release(data, key, current)?;
    let release: serde_json::Value = serde_json::from_slice(data).map_err(|e| e.to_string())?;
    let body = release["body"].as_str().unwrap_or("");
    let (notes_zh, notes_en) = extract_release_notes(body, &manifest.notes, &manifest.notes_en);
    Ok((manifest, envelope, notes_zh, notes_en))
}

fn release_notes_without_key(
    data: &[u8],
    expected_version: &str,
) -> Result<InstalledReleaseNotes, String> {
    let release: serde_json::Value = serde_json::from_slice(data).map_err(|e| e.to_string())?;
    if release["tag_name"].as_str() != Some(&format!("v{expected_version}"))
        || release["draft"].as_bool() == Some(true)
        || release["prerelease"].as_bool() == Some(true)
    {
        return Err("Release 版本不匹配".into());
    }
    let body = release["body"].as_str().unwrap_or("");
    let (notes_zh, notes_en) = extract_release_notes(body, "", "");
    Ok(InstalledReleaseNotes {
        version: expected_version.to_string(),
        notes_zh,
        notes_en,
    })
}

pub(crate) fn is_newer_version(current: &str, previous: &str) -> bool {
    match (Version::parse(current), Version::parse(previous)) {
        (Ok(cur), Ok(prev)) => cur > prev,
        _ => false,
    }
}

pub(crate) fn has_installed_update_record(version: &str) -> bool {
    let Ok(root) = updates_base_dir() else {
        return false;
    };
    let dir = root.join(version);
    dir.join("notes.json").is_file() || dir.join("signed.json").is_file()
}

fn write_notes_file_to_dir(dir: &Path, notes: &InstalledReleaseNotes) -> Result<(), String> {
    if !notes.has_content() {
        return Ok(());
    }
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    serde_json::to_writer_pretty(&mut tmp, notes).map_err(|e| e.to_string())?;
    tmp.as_file().sync_all().map_err(|e| e.to_string())?;
    tmp.persist(dir.join("notes.json"))
        .map_err(|e| e.error.to_string())?;
    Ok(())
}

fn load_installed_release_notes_from_dir(
    dir: &Path,
    version: &str,
) -> Option<InstalledReleaseNotes> {
    let notes_path = dir.join("notes.json");
    if let Ok(meta) = fs::metadata(&notes_path) {
        if meta.len() <= NOTES_FILE_LIMIT {
            if let Ok(bytes) = fs::read(&notes_path) {
                if let Ok(notes) = serde_json::from_slice::<InstalledReleaseNotes>(&bytes) {
                    if notes.version == version && notes.has_content() {
                        return Some(notes);
                    }
                }
            }
        }
    }
    let signed_path = dir.join("signed.json");
    let meta = fs::metadata(&signed_path).ok()?;
    if meta.len() > 65536 {
        return None;
    }
    let envelope: Envelope = serde_json::from_slice(&fs::read(&signed_path).ok()?).ok()?;
    let manifest: Manifest = serde_json::from_str(&envelope.manifest).ok()?;
    if manifest.version != version {
        return None;
    }
    let (notes_zh, notes_en) = extract_release_notes("", &manifest.notes, &manifest.notes_en);
    let notes = InstalledReleaseNotes {
        version: version.to_string(),
        notes_zh,
        notes_en,
    };
    notes.has_content().then_some(notes)
}

pub(crate) fn load_installed_release_notes(version: &str) -> Option<InstalledReleaseNotes> {
    let dir = updates_base_dir().ok()?.join(version);
    load_installed_release_notes_from_dir(&dir, version)
}

/// 标记某个 SHA-256 候选包安装/启动失败，防止后台自动更新反复死循环重试
pub(crate) fn record_failed(man: &Manifest) -> Result<(), String> {
    let dir = updates_base_dir()?.join(&man.version);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::write(
        dir.join(format!("failed-{}", man.sha256.to_ascii_lowercase())),
        b"Launch/replace failed; manual retry allowed",
    )
    .map_err(|e| e.to_string())
}

type SignedManifestCache = Arc<Mutex<Option<(Manifest, Vec<u8>, usize, String, String)>>>;

/// 驻留后台进程独占的自动更新控制器
pub struct Updates {
    snapshot: Arc<Mutex<UpdateSnapshot>>,
    busy: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    manifest: SignedManifestCache,
    staged: Arc<Mutex<Option<(PathBuf, Manifest)>>>,
    notify: Arc<dyn Fn(UpdateSnapshot) + Send + Sync>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Updates {
    pub fn new(notify: impl Fn(UpdateSnapshot) + Send + Sync + 'static) -> Self {
        Self {
            snapshot: Arc::new(Mutex::new(UpdateSnapshot::default())),
            busy: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(AtomicBool::new(false)),
            manifest: Arc::new(Mutex::new(None)),
            staged: Arc::new(Mutex::new(None)),
            notify: Arc::new(notify),
            worker: None,
        }
    }

    pub fn snapshot(&self) -> UpdateSnapshot {
        self.snapshot.lock().clone()
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    pub fn set_installed_release_notes(&self, notes: Option<InstalledReleaseNotes>) {
        let snap = {
            let mut guard = self.snapshot.lock();
            guard.installed_release_notes = notes;
            guard.clone()
        };
        (self.notify)(snap);
    }

    pub fn set_error(&self, failure: Failure, detail: Option<String>) {
        let snap = {
            let mut guard = self.snapshot.lock();
            guard.status = Status::Error(failure);
            guard.error_detail = detail;
            guard.clone()
        };
        (self.notify)(snap);
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
        self.staged.lock().take();
        let snap = {
            let mut guard = self.snapshot.lock();
            guard.status = Status::Cancelled;
            guard.bytes_per_sec = 0;
            guard.error_detail = None;
            guard.clone()
        };
        (self.notify)(snap);
    }

    /// 后台静默补拉当前已安装版本的更新说明（本地无缓存时使用）
    pub fn fetch_installed_notes_async(&self, version: String, mirrors: Vec<String>) {
        let snapshot = self.snapshot.clone();
        let notify = self.notify.clone();
        thread::spawn(move || {
            let Ok(transport) = network::Transport::new(&mirrors) else {
                return;
            };
            let url = format!("{RELEASE_BY_TAG_PREFIX}{version}");
            let cancel = AtomicBool::new(false);
            let version_ref = version.as_str();
            let fetched = network::run(async {
                let (notes, _) = transport
                    .metadata(&url, &cancel, |data| {
                        if let Some(key) = KEY {
                            let (man, _, notes_zh, notes_en) =
                                signed_release_with_notes(data, key, version_ref)?;
                            if man.version != version_ref {
                                return Err("release version mismatch".into());
                            }
                            Ok(InstalledReleaseNotes {
                                version: man.version,
                                notes_zh,
                                notes_en,
                            })
                        } else {
                            release_notes_without_key(data, version_ref)
                        }
                    })
                    .await?;
                Ok(notes)
            });
            let Ok(notes) = fetched else {
                return;
            };
            if !notes.has_content() {
                return;
            }
            if let Ok(dir) = updates_base_dir().map(|root| root.join(&version)) {
                let _ = write_notes_file_to_dir(&dir, &notes);
            }
            let snap = {
                let mut guard = snapshot.lock();
                if guard
                    .installed_release_notes
                    .as_ref()
                    .is_some_and(|existing| existing.version == version)
                {
                    guard.installed_release_notes = Some(notes);
                    Some(guard.clone())
                } else {
                    None
                }
            };
            if let Some(snap) = snap {
                notify(snap);
            }
        });
    }

    pub fn run(&mut self, download: bool, mirrors: Vec<String>) {
        self.start(download, false, mirrors);
    }

    pub fn automatic_check(&mut self, mirrors: Vec<String>) {
        self.start(false, true, mirrors);
    }

    fn start(&mut self, download: bool, automatic: bool, mirrors: Vec<String>) {
        if self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        self.cancel.store(false, Ordering::Release);
        self.staged.lock().take();
        if !download {
            self.manifest.lock().take();
        }
        let initial_snap = {
            let mut state = self.snapshot.lock();
            state.bytes_per_sec = 0;
            state.error_detail = None;
            state.status = if download {
                Status::Downloading(0, state.release_size)
            } else {
                Status::Checking
            };
            if !download {
                state.release_notes.clear();
                state.release_notes_en.clear();
                state.release_size = 0;
            }
            state.clone()
        };
        (self.notify)(initial_snap);

        let (st, busy, c, m, ready, notify) = (
            self.snapshot.clone(),
            self.busy.clone(),
            self.cancel.clone(),
            self.manifest.clone(),
            self.staged.clone(),
            self.notify.clone(),
        );

        self.worker = Some(thread::spawn(move || {
            let result = (|| -> Result<Status, String> {
                let Some(key) = KEY else {
                    return Ok(Status::Error(Failure::Unavailable));
                };
                let transport = network::Transport::new(&mirrors)?;
                network::run(async {
                    if !download {
                        let ((man, envelope, notes_zh, notes_en), route) = transport
                            .metadata(LATEST, &c, |data| {
                                signed_release_with_notes(data, key, env!("APP_VERSION"))
                            })
                            .await?;
                        if man.version == env!("APP_VERSION") {
                            return Ok(Status::Current);
                        }
                        if automatic
                            && updates_base_dir()?
                                .join(&man.version)
                                .join(format!("failed-{}", man.sha256.to_ascii_lowercase()))
                                .is_file()
                        {
                            return Ok(Status::Error(Failure::AutomaticInstallPaused));
                        }
                        {
                            let mut state = st.lock();
                            state.release_size = man.size;
                            state.release_notes = notes_zh.clone();
                            state.release_notes_en = notes_en.clone();
                        }
                        let version = man.version.clone();
                        *m.lock() = Some((man, envelope, route, notes_zh, notes_en));
                        return Ok(Status::Available(version));
                    }

                    let (man, envelope, preferred, notes_zh, notes_en) = m
                        .lock()
                        .clone()
                        .ok_or("请先检查并获取已签名的更新清单")?;
                    let dir = updates_base_dir()?.join(&man.version);
                    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                    let exe = dir.join(ASSET_NAME);
                    if exe.exists() && verified(&exe, &man).is_err() {
                        let quarantine = tempfile::Builder::new()
                            .prefix("rejected-")
                            .tempdir_in(&dir)
                            .map_err(|e| e.to_string())?;
                        fs::rename(&exe, quarantine.path().join("candidate.bin"))
                            .map_err(|e| e.to_string())?;
                        let _ = quarantine.keep();
                    }
                    if c.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    if !exe.exists() {
                        let part = dir.join(format!("{}.part", man.sha256.to_ascii_lowercase()));
                        let previous =
                            std::cell::Cell::new(part.metadata().map_or(0, |meta| meta.len()));
                        let received = std::cell::Cell::new(0u64);
                        let started = std::time::Instant::now();
                        transport
                            .download(
                                &asset_url(&man.version),
                                preferred,
                                &part,
                                network::Expected {
                                    size: man.size,
                                    sha256: &man.sha256,
                                },
                                &c,
                                |n| {
                                    received.set(
                                        received
                                            .get()
                                            .saturating_add(n.saturating_sub(previous.replace(n))),
                                    );
                                    let snap = {
                                        let mut state = st.lock();
                                        state.bytes_per_sec = (received.get() as f64
                                            / started.elapsed().as_secs_f64().max(0.001))
                                            as u64;
                                        if !c.load(Ordering::Acquire) {
                                            state.status = Status::Downloading(n, man.size);
                                        }
                                        state.clone()
                                    };
                                    notify(snap);
                                },
                            )
                            .await?;
                        if c.load(Ordering::Acquire) {
                            return Err("cancelled".into());
                        }
                        verified(&part, &man)?;
                        fs::rename(&part, &exe).map_err(|e| e.to_string())?;
                    }
                    verified(&exe, &man)?;
                    let mut tmp =
                        tempfile::NamedTempFile::new_in(&dir).map_err(|e| e.to_string())?;
                    tmp.write_all(&envelope)
                        .and_then(|_| tmp.as_file().sync_all())
                        .map_err(|e| e.to_string())?;
                    tmp.persist(dir.join("signed.json"))
                        .map_err(|e| e.error.to_string())?;
                    let notes = InstalledReleaseNotes {
                        version: man.version.clone(),
                        notes_zh,
                        notes_en,
                    };
                    if let Err(e) = write_notes_file_to_dir(&dir, &notes) {
                        crate::logger::log_info(&format!("保存更新说明缓存失败: {e}"));
                    }
                    let version = man.version.clone();
                    *ready.lock() = Some((exe, man));
                    Ok(Status::Ready(version))
                })
            })();

            let final_snap = {
                let mut state = st.lock();
                if c.load(Ordering::Acquire) {
                    state.status = Status::Cancelled;
                    state.error_detail = None;
                } else {
                    match result {
                        Ok(status) => {
                            state.status = status;
                            state.error_detail = None;
                        }
                        Err(err) => {
                            crate::logger::log_info(&format!("自动更新任务失败: {err}"));
                            state.status = Status::Error(if download {
                                Failure::Download
                            } else {
                                Failure::Check
                            });
                            state.error_detail = Some(err);
                        }
                    }
                }
                if !matches!(state.status, Status::Ready(_)) {
                    ready.lock().take();
                }
                busy.store(false, Ordering::Release);
                state.clone()
            };
            notify(final_snap);
        }));
    }

    pub fn install_input(&self) -> Result<(PathBuf, Manifest), String> {
        if KEY.is_none()
            || self.busy.load(Ordering::Acquire)
            || self.cancel.load(Ordering::Acquire)
            || !matches!(self.snapshot.lock().status, Status::Ready(_))
        {
            return Err("当前没有已验签且可安装的更新包".into());
        }
        self.staged
            .lock()
            .clone()
            .ok_or("未找到已就绪的更新候选文件".into())
    }

    pub fn open_dir(&self) -> Result<(), String> {
        let (p, m) = self
            .staged
            .lock()
            .clone()
            .ok_or("当前没有已校验的更新包")?;
        verified(&p, &m)?;
        std::process::Command::new(
            std::env::var_os("SYSTEMROOT")
                .map(PathBuf::from)
                .ok_or("未找到 SYSTEMROOT 环境变量")?
                .join("explorer.exe"),
        )
        .arg(p.parent().ok_or("更新缓存目录无效")?)
        .spawn()
        .map_err(|e| e.to_string())?;
        Ok(())
    }
}

impl Drop for Updates {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn signed() -> (Envelope, String, Manifest) {
        let k = SigningKey::from_bytes(&[11u8; 32]);
        let m = Manifest {
            target: "x86_64-pc-windows-msvc".into(),
            notes: String::new(),
            notes_en: String::new(),
            version: "1.2.3".into(),
            size: 3,
            sha256: hex::encode(Sha256::digest(b"abc")),
        };
        let s = serde_json::to_string(&m).unwrap();
        (
            Envelope {
                signature: hex::encode(k.sign(s.as_bytes()).to_bytes()),
                manifest: s,
            },
            hex::encode(k.verifying_key().as_bytes()),
            m,
        )
    }

    #[test]
    fn verify_and_reject_tamper() {
        let (mut e, k, _) = signed();
        assert!(validate(&e, &k, "0.1.0").is_ok());
        assert!(validate(&e, &k, "2.0.0").is_err());
        e.manifest.push(' ');
        assert!(validate(&e, &k, "0.1.0").is_err());
    }

    #[test]
    fn release_body_preserves_signed_envelope_and_extracts_bilingual_notes() {
        let (envelope, key, expected) = signed();
        let body = format!(
            "<!-- lang:zh -->\n### 更新内容\n- 新增自动更新\n\n---\n\n<!-- lang:en -->\n### What's New\n- Added auto update\n\n<!-- mimonitor-update-manifest\n{}\n-->\n",
            serde_json::to_string(&envelope).unwrap()
        );
        let release = serde_json::json!({
            "body": body,
            "tag_name": "v1.2.3",
            "draft": false,
            "prerelease": false
        });
        let (man, _, zh, en) =
            signed_release_with_notes(&serde_json::to_vec(&release).unwrap(), &key, "0.2.0")
                .unwrap();
        assert_eq!(man.version, expected.version);
        assert!(zh.contains("新增自动更新"));
        assert!(!zh.contains("mimonitor-update-manifest"));
        assert!(en.contains("Added auto update"));
    }

    #[test]
    fn release_tag_and_signature_must_describe_same_stable_release() {
        let (envelope, key, _) = signed();
        let body = format!(
            "Notes\r\n<!-- mimonitor-update-manifest\r\n{}\r\n-->\r\n",
            serde_json::to_string(&envelope).unwrap()
        );
        let mut release = serde_json::json!({
            "body": body,
            "tag_name": "v1.2.3",
            "draft": false,
            "prerelease": false
        });
        assert!(signed_release(&serde_json::to_vec(&release).unwrap(), &key, "1.0.0").is_ok());
        release["tag_name"] = "v1.2.4".into();
        assert!(signed_release(&serde_json::to_vec(&release).unwrap(), &key, "1.0.0").is_err());
        release["tag_name"] = "v1.2.3".into();
        release["prerelease"] = true.into();
        assert!(signed_release(&serde_json::to_vec(&release).unwrap(), &key, "1.0.0").is_err());
    }
}
