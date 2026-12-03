//! Remote file operations with conflict detection.
//!
//! Writes are guarded by a content hash precondition (`baseSha256`): the file is
//! re-hashed immediately before writing and a mismatch returns a conflict with
//! the current content instead of silently overwriting what the IDE saved.
//! Writes are atomic (temp file in the same directory + rename) and preserve
//! the original encoding/BOM and Unix permissions.

pub mod policy;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

pub use policy::{Classification, PathError};

pub const DEFAULT_READ_LIMIT: u64 = 2 * 1024 * 1024;
pub const MAX_READ_LIMIT: u64 = 16 * 1024 * 1024;
pub const MAX_WRITE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_UPLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_LIST_ENTRIES: usize = 5000;
pub const MAX_THUMB_SOURCE_BYTES: u64 = 32 * 1024 * 1024;
pub const MIN_THUMB_DIM: u32 = 32;
pub const MAX_THUMB_DIM: u32 = 512;
pub const DEFAULT_THUMB_DIM: u32 = 160;
const THUMB_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
const THUMB_CACHE_MAX_ENTRIES: usize = 128;
const DIR_COUNT_BUDGET: Duration = Duration::from_millis(120);
const DIR_COUNT_CAP: u32 = 10_000;
const UPLOAD_TTL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub kind: &'static str,
    pub size: u64,
    pub modified_ms: Option<i64>,
    pub hidden: bool,
    pub sensitive: bool,
    pub symlink: bool,
    pub readonly: bool,
    /// Number of visible items directly inside a directory (best-effort, bounded by a short time budget).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_count: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Listing {
    pub path: String,
    pub parent: Option<String>,
    pub entries: Vec<Entry>,
    pub truncated: bool,
    /// Entries hidden because they are blocked by policy.
    pub blocked: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileContent {
    pub path: String,
    pub encoding: String,
    pub bom: bool,
    pub text: Option<String>,
    pub sha256: String,
    pub size: u64,
    pub truncated: bool,
    pub modified_ms: Option<i64>,
    pub line_ending: &'static str,
    pub sensitive: bool,
    pub language: Option<&'static str>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteRequest {
    pub path: String,
    pub text: String,
    /// SHA-256 of the content the edit was based on; `None` = create new file.
    pub base_sha256: Option<String>,
    /// Encoding label to write with (default: utf-8). BOM preserved via `bom`.
    #[serde(default)]
    pub encoding: Option<String>,
    #[serde(default)]
    pub bom: bool,
    #[serde(default)]
    pub create_only: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteOutcome {
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub created: bool,
}

#[derive(Debug)]
pub enum FsError {
    Path(PathError),
    Conflict {
        current_sha256: Option<String>,
        current_text: Option<String>,
        suggested_copy: String,
    },
    TooLarge,
    Invalid(String),
    Io(std::io::Error),
}

impl From<PathError> for FsError {
    fn from(e: PathError) -> Self {
        FsError::Path(e)
    }
}
impl From<std::io::Error> for FsError {
    fn from(e: std::io::Error) -> Self {
        FsError::Io(e)
    }
}

fn mtime_ms(m: &std::fs::Metadata) -> Option<i64> {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
}

fn is_hidden(name: &str, _meta: &std::fs::Metadata) -> bool {
    if name.starts_with('.') {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        if _meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0 {
            return true;
        }
    }
    false
}

pub fn language_for(path: &Path) -> Option<&'static str> {
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    match name.as_str() {
        "dockerfile" => return Some("dockerfile"),
        "makefile" => return Some("makefile"),
        "cargo.lock" => return Some("toml"),
        _ => {}
    }
    let ext = path.extension()?.to_string_lossy().to_lowercase();
    Some(match ext.as_str() {
        "rs" => "rust",
        "kt" | "kts" => "kotlin",
        "java" => "java",
        "ts" | "tsx" | "mts" | "cts" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "py" => "python",
        "go" => "go",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "cpp",
        "cs" => "csharp",
        "swift" => "swift",
        "rb" => "ruby",
        "php" => "php",
        "json" | "jsonc" | "json5" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "xml" | "xaml" | "svg" | "plist" => "xml",
        "html" | "htm" => "html",
        "css" | "scss" | "less" => "css",
        "md" | "markdown" | "mdx" => "markdown",
        "sh" | "bash" | "zsh" | "fish" => "shell",
        "ps1" | "psm1" | "psd1" => "powershell",
        "bat" | "cmd" => "batch",
        "sql" => "sql",
        "gradle" => "groovy",
        "lua" => "lua",
        "dart" => "dart",
        "vue" => "vue",
        "svelte" => "svelte",
        "ini" | "cfg" | "conf" | "properties" | "env" => "ini",
        "diff" | "patch" => "diff",
        _ => return None,
    })
}

/// Decode bytes into text. Returns (encoding label, had BOM, text) or None for binary.
pub fn decode_text(bytes: &[u8], hint: Option<&str>) -> Option<(String, bool, String)> {
    if let Some(label) = hint.filter(|h| !h.eq_ignore_ascii_case("auto")) {
        let enc = encoding_rs::Encoding::for_label(label.as_bytes())?;
        let (text, _, malformed) = enc.decode(bytes);
        if malformed {
            return None;
        }
        return Some((enc.name().to_lowercase(), false, text.into_owned()));
    }
    if let Some((enc, bom_len)) = encoding_rs::Encoding::for_bom(bytes) {
        let (text, malformed) = enc.decode_without_bom_handling(&bytes[bom_len..]);
        if malformed {
            return None;
        }
        return Some((enc.name().to_lowercase(), true, text.into_owned()));
    }
    let probe = &bytes[..bytes.len().min(8192)];
    if probe.contains(&0) {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => Some(("utf-8".into(), false, s.to_string())),
        Err(e) => {
            // A truncated read may cut a multi-byte character at the end.
            if e.error_len().is_none() && bytes.len() - e.valid_up_to() < 4 {
                let s = std::str::from_utf8(&bytes[..e.valid_up_to()]).ok()?;
                Some(("utf-8".into(), false, s.to_string()))
            } else {
                None
            }
        }
    }
}

fn encode_text(text: &str, label: Option<&str>, bom: bool) -> Result<Vec<u8>, FsError> {
    let enc = match label {
        None => encoding_rs::UTF_8,
        Some(l) => encoding_rs::Encoding::for_label(l.as_bytes())
            .ok_or_else(|| FsError::Invalid(format!("unknown encoding '{l}'")))?,
    };
    let mut out = Vec::new();
    if enc == encoding_rs::UTF_16LE {
        if bom {
            out.extend_from_slice(&[0xFF, 0xFE]);
        }
        for u in text.encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        return Ok(out);
    }
    if enc == encoding_rs::UTF_16BE {
        if bom {
            out.extend_from_slice(&[0xFE, 0xFF]);
        }
        for u in text.encode_utf16() {
            out.extend_from_slice(&u.to_be_bytes());
        }
        return Ok(out);
    }
    if bom && enc == encoding_rs::UTF_8 {
        out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    let (bytes, _, unmappable) = enc.encode(text);
    if unmappable {
        return Err(FsError::Invalid(format!(
            "text contains characters that cannot be encoded as {}",
            enc.name()
        )));
    }
    out.extend_from_slice(&bytes);
    Ok(out)
}

fn line_ending(text: &str) -> &'static str {
    let crlf = text.matches("\r\n").count();
    let lf = text.matches('\n').count() - crlf;
    if crlf > lf {
        "crlf"
    } else {
        "lf"
    }
}

fn conflict_copy_name(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    path.with_file_name(format!("{stem} (phone {stamp}){ext}"))
        .to_string_lossy()
        .into_owned()
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedUpload {
    upload_id: String,
    device_id: String,
    final_path: PathBuf,
    temp_path: PathBuf,
    size: u64,
    received: u64,
    sha256: Option<String>,
    overwrite: bool,
    updated_at_ms: i64,
}

struct UploadSession {
    device_id: String,
    final_path: PathBuf,
    temp_path: PathBuf,
    size: u64,
    received: u64,
    sha256: Option<String>,
    overwrite: bool,
    last_activity: Instant,
    updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadView {
    pub upload_id: String,
    pub path: String,
    pub size: u64,
    pub received: u64,
    pub complete: bool,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
struct ThumbKey {
    path: PathBuf,
    size: u64,
    mtime_ms: i64,
    w: u32,
    h: u32,
}

struct ThumbValue {
    bytes: Vec<u8>,
    mime: &'static str,
    etag: String,
    tick: u64,
}

#[derive(Default)]
struct ThumbCache {
    entries: HashMap<ThumbKey, ThumbValue>,
    bytes: usize,
    clock: u64,
}

impl ThumbCache {
    fn get(&mut self, key: &ThumbKey) -> Option<(Vec<u8>, &'static str, String)> {
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        let entry = self.entries.get_mut(key)?;
        entry.tick = tick;
        Some((entry.bytes.clone(), entry.mime, entry.etag.clone()))
    }

    fn insert(&mut self, key: ThumbKey, bytes: Vec<u8>, mime: &'static str, etag: String) {
        if bytes.len() > THUMB_CACHE_MAX_BYTES / 2 {
            return;
        }
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.bytes.len());
        }
        self.bytes += bytes.len();
        self.entries.insert(
            key,
            ThumbValue {
                bytes,
                mime,
                etag,
                tick,
            },
        );
        while self.entries.len() > THUMB_CACHE_MAX_ENTRIES || self.bytes > THUMB_CACHE_MAX_BYTES {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.tick)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(removed.bytes.len());
            }
        }
    }
}

pub struct FileService {
    write_locks: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
    uploads: Mutex<HashMap<String, Arc<Mutex<UploadSession>>>>,
    uploads_file: parking_lot::RwLock<Option<PathBuf>>,
    thumb_cache: Mutex<ThumbCache>,
}

impl Default for FileService {
    fn default() -> Self {
        Self::new()
    }
}

impl FileService {
    pub fn new() -> Self {
        Self {
            write_locks: Mutex::new(HashMap::new()),
            uploads: Mutex::new(HashMap::new()),
            uploads_file: parking_lot::RwLock::new(None),
            thumb_cache: Mutex::new(ThumbCache::default()),
        }
    }

    /// Persist active upload sessions in `<data dir>/uploads.json` so large uploads can resume
    /// even after a desktop restart.
    pub fn set_uploads_file(&self, path: PathBuf) {
        let now_ms = crate::util::now_ms();
        let ttl_ms = UPLOAD_TTL.as_millis() as i64;
        if let Some(items) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Vec<PersistedUpload>>(&t).ok())
        {
            let mut ups = self.uploads.lock();
            for item in items {
                if now_ms.saturating_sub(item.updated_at_ms) > ttl_ms {
                    let _ = std::fs::remove_file(&item.temp_path);
                    continue;
                }
                let Ok(meta) = std::fs::metadata(&item.temp_path) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let received = item.received.min(meta.len()).min(item.size);
                ups.insert(
                    item.upload_id,
                    Arc::new(Mutex::new(UploadSession {
                        device_id: item.device_id,
                        final_path: item.final_path,
                        temp_path: item.temp_path,
                        size: item.size,
                        received,
                        sha256: item.sha256,
                        overwrite: item.overwrite,
                        last_activity: Instant::now(),
                        updated_at_ms: item.updated_at_ms,
                    })),
                );
            }
        }
        *self.uploads_file.write() = Some(path);
        self.persist_uploads();
    }

    fn persist_uploads(&self) {
        let Some(path) = self.uploads_file.read().clone() else {
            return;
        };
        let snapshot: Vec<PersistedUpload> = {
            let ups = self.uploads.lock();
            ups.iter()
                .map(|(id, u)| {
                    let g = u.lock();
                    PersistedUpload {
                        upload_id: id.clone(),
                        device_id: g.device_id.clone(),
                        final_path: g.final_path.clone(),
                        temp_path: g.temp_path.clone(),
                        size: g.size,
                        received: g.received,
                        sha256: g.sha256.clone(),
                        overwrite: g.overwrite,
                        updated_at_ms: g.updated_at_ms,
                    }
                })
                .collect()
        };
        if snapshot.is_empty() {
            let _ = std::fs::remove_file(&path);
            return;
        }
        if let Ok(text) = serde_json::to_string(&snapshot) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }

    fn lock_for(&self, p: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let mut m = self.write_locks.lock();
        if m.len() > 1024 {
            m.retain(|_, l| Arc::strong_count(l) > 1);
        }
        m.entry(p.to_path_buf()).or_default().clone()
    }

    pub fn roots(extra: &[String]) -> Vec<Entry> {
        let mut out = Vec::new();
        let mut add = |p: PathBuf, label: Option<&str>| {
            if let Ok(m) = std::fs::metadata(&p) {
                if m.is_dir() && !out.iter().any(|e: &Entry| e.path == p.to_string_lossy()) {
                    out.push(Entry {
                        name: label
                            .map(|l| l.to_string())
                            .unwrap_or_else(|| p.to_string_lossy().into_owned()),
                        path: p.to_string_lossy().into_owned(),
                        kind: "dir",
                        size: 0,
                        modified_ms: mtime_ms(&m),
                        hidden: false,
                        sensitive: false,
                        symlink: false,
                        readonly: m.permissions().readonly(),
                        item_count: None,
                    });
                }
            }
        };
        for e in extra {
            add(PathBuf::from(e), None);
        }
        if let Some(h) = dirs::home_dir() {
            add(h.clone(), Some("Home"));
            for d in [
                "Desktop",
                "Documents",
                "Downloads",
                "Projects",
                "projects",
                "code",
                "src",
                "dev",
                "repos",
                "workspace",
            ] {
                add(h.join(d), Some(d));
            }
        }
        #[cfg(windows)]
        for letter in b'C'..=b'Z' {
            let root = PathBuf::from(format!("{}:\\", letter as char));
            if root.exists() {
                add(root, None);
            }
        }
        #[cfg(not(windows))]
        add(PathBuf::from("/"), Some("/"));
        out
    }

    pub fn list(&self, raw: &str, show_hidden: bool) -> Result<Listing, FsError> {
        let (dir, _) = policy::resolve_existing(raw)?;
        if !dir.is_dir() {
            return Err(FsError::Invalid("not a directory".into()));
        }
        let mut entries = Vec::new();
        let mut blocked = 0;
        let mut truncated = false;
        for e in std::fs::read_dir(&dir)? {
            let Ok(e) = e else { continue };
            let name = e.file_name().to_string_lossy().into_owned();
            let path = e.path();
            let Ok(lmeta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let symlink = lmeta.file_type().is_symlink();
            let meta = if symlink {
                std::fs::metadata(&path).unwrap_or(lmeta.clone())
            } else {
                lmeta.clone()
            };
            let class = if symlink {
                policy::dunce_canonicalize(&path)
                    .map(|c| policy::classify(&c))
                    .unwrap_or(Classification::Normal)
                    .max_with(policy::classify(&path))
            } else {
                policy::classify(&path)
            };
            if class == Classification::Denied {
                blocked += 1;
                continue;
            }
            let hidden = is_hidden(&name, &lmeta);
            if hidden && !show_hidden {
                continue;
            }
            if entries.len() >= MAX_LIST_ENTRIES {
                truncated = true;
                break;
            }
            entries.push(Entry {
                kind: if meta.is_dir() {
                    "dir"
                } else if meta.is_file() {
                    "file"
                } else {
                    "other"
                },
                size: if meta.is_file() { meta.len() } else { 0 },
                modified_ms: mtime_ms(&meta),
                hidden,
                sensitive: class == Classification::Sensitive,
                symlink,
                readonly: meta.permissions().readonly(),
                item_count: None,
                name,
                path: path.to_string_lossy().into_owned(),
            });
        }
        entries.sort_by_cached_key(|e| (e.kind != "dir", e.name.to_lowercase()));
        // Best-effort item counts for visible folders, capped by a short total budget so huge
        // directories or slow network mounts never stall folder listing.
        let count_deadline = Instant::now() + DIR_COUNT_BUDGET;
        for entry in &mut entries {
            if entry.kind != "dir" || entry.symlink {
                continue;
            }
            if Instant::now() >= count_deadline {
                break;
            }
            entry.item_count = count_dir_items(Path::new(&entry.path), show_hidden, count_deadline);
        }
        Ok(Listing {
            parent: dir.parent().map(|p| p.to_string_lossy().into_owned()),
            path: dir.to_string_lossy().into_owned(),
            entries,
            truncated,
            blocked,
        })
    }

    /// Generate (or serve from cache) a resized thumbnail of an image file.
    /// Follows the exact same security policy as `download`: denied and sensitive files are refused.
    pub fn thumbnail(
        &self,
        raw: &str,
        max_w: u32,
        max_h: u32,
    ) -> Result<(Vec<u8>, &'static str, String), FsError> {
        let (path, class) = policy::resolve_existing(raw)?;
        if class == Classification::Sensitive {
            return Err(FsError::Path(PathError::Io(
                "sensitive files cannot be thumbnailed".into(),
            )));
        }
        let meta = std::fs::metadata(&path)?;
        if !meta.is_file() {
            return Err(FsError::Invalid("not a regular file".into()));
        }
        if meta.len() > MAX_THUMB_SOURCE_BYTES {
            return Err(FsError::TooLarge);
        }
        let bucket = |d: u32| {
            let clamped = d.clamp(MIN_THUMB_DIM, MAX_THUMB_DIM);
            clamped.div_ceil(32) * 32
        };
        let w = bucket(max_w);
        let h = bucket(max_h);
        let mtime = mtime_ms(&meta).unwrap_or(0);
        let key = ThumbKey {
            path: path.clone(),
            size: meta.len(),
            mtime_ms: mtime,
            w,
            h,
        };
        if let Some(hit) = self.thumb_cache.lock().get(&key) {
            return Ok(hit);
        }
        let reader = image::ImageReader::open(&path)
            .map_err(FsError::Io)?
            .with_guessed_format()
            .map_err(FsError::Io)?;
        let img = reader
            .decode()
            .map_err(|e| FsError::Invalid(format!("unsupported image: {e}")))?;
        let thumb = img.thumbnail(w, h);
        let mut out = Vec::new();
        let mime = if thumb.color().has_alpha() {
            thumb
                .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
                .map_err(|e| FsError::Invalid(format!("thumbnail encode failed: {e}")))?;
            "image/png"
        } else {
            let rgb = thumb.to_rgb8();
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82);
            enc.encode_image(&rgb)
                .map_err(|e| FsError::Invalid(format!("thumbnail encode failed: {e}")))?;
            "image/jpeg"
        };
        let etag = format!("\"{}-{}-{w}x{h}\"", meta.len(), mtime);
        self.thumb_cache
            .lock()
            .insert(key, out.clone(), mime, etag.clone());
        Ok((out, mime, etag))
    }

    pub fn read(
        &self,
        raw: &str,
        max_bytes: Option<u64>,
        allow_sensitive: bool,
        encoding: Option<&str>,
    ) -> Result<FileContent, FsError> {
        let (path, class) = policy::resolve_existing(raw)?;
        if class == Classification::Sensitive && !allow_sensitive {
            return Err(FsError::Path(PathError::Io(
                "this file may contain secrets; confirm on the phone to open it".into(),
            )));
        }
        let meta = std::fs::metadata(&path)?;
        if !meta.is_file() {
            return Err(FsError::Invalid("not a regular file".into()));
        }
        let limit = max_bytes.unwrap_or(DEFAULT_READ_LIMIT).min(MAX_READ_LIMIT);
        let size = meta.len();
        let bytes = if size <= limit {
            std::fs::read(&path)?
        } else {
            use std::io::Read;
            let mut buf = vec![0u8; limit as usize];
            let mut f = std::fs::File::open(&path)?;
            f.read_exact(&mut buf)?;
            buf
        };
        let truncated = size > limit;
        // The version hash always covers the full file, never the truncated view.
        let sha = if truncated {
            hash_file(&path)?
        } else {
            crate::util::sha256_hex(&bytes)
        };
        let decoded = decode_text(&bytes, encoding);
        let (encoding, bom, text) = match decoded {
            Some((e, b, t)) => (e, b, Some(t)),
            None => ("binary".to_string(), false, None),
        };
        Ok(FileContent {
            path: path.to_string_lossy().into_owned(),
            line_ending: text.as_deref().map(line_ending).unwrap_or("lf"),
            encoding,
            bom,
            text,
            sha256: sha,
            size,
            truncated,
            modified_ms: mtime_ms(&meta),
            sensitive: class == Classification::Sensitive,
            language: language_for(&path),
        })
    }

    pub async fn write(&self, req: WriteRequest) -> Result<WriteOutcome, FsError> {
        if req.text.len() > MAX_WRITE_BYTES {
            return Err(FsError::TooLarge);
        }
        let (path, _) = policy::resolve_new(&req.path)?;
        let lock = self.lock_for(&path);
        let _guard = lock.lock().await;
        let p2 = path.clone();
        let base = req.base_sha256.clone();
        let create_only = req.create_only || base.is_none();
        let bytes = encode_text(&req.text, req.encoding.as_deref(), req.bom)?;
        tokio::task::spawn_blocking(move || {
            write_checked(&p2, &bytes, base.as_deref(), create_only)
        })
        .await
        .map_err(|e| FsError::Io(std::io::Error::other(e)))?
    }

    pub fn mkdir(&self, raw: &str) -> Result<String, FsError> {
        let (path, _) = policy::resolve_new(raw)?;
        std::fs::create_dir(&path)?;
        Ok(path.to_string_lossy().into_owned())
    }

    pub fn rename(&self, from: &str, to: &str, overwrite: bool) -> Result<String, FsError> {
        let (src, _) = policy::resolve_existing(from)?;
        let (dst, _) = policy::resolve_new(to)?;
        if dst.exists() && !overwrite {
            return Err(FsError::Conflict {
                current_sha256: None,
                current_text: None,
                suggested_copy: conflict_copy_name(&dst),
            });
        }
        std::fs::rename(&src, &dst)?;
        Ok(dst.to_string_lossy().into_owned())
    }

    /// Move to the OS trash / recycle bin (recoverable on the desktop).
    pub fn delete(&self, raw: &str, base_sha256: Option<&str>) -> Result<(), FsError> {
        let (path, _) = policy::resolve_existing(raw)?;
        if let Some(base) = base_sha256 {
            if path.is_file() {
                let cur = hash_file(&path)?;
                if cur != base {
                    return Err(FsError::Conflict {
                        current_sha256: Some(cur),
                        current_text: None,
                        suggested_copy: String::new(),
                    });
                }
            }
        }
        trash::delete(&path).map_err(|e| FsError::Io(std::io::Error::other(e.to_string())))
    }

    pub fn search(
        &self,
        root: &str,
        query: &str,
        content: bool,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>, FsError> {
        let (root, _) = policy::resolve_existing(root)?;
        let q = query.to_lowercase();
        if q.trim().is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 500);
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut out = Vec::new();
        let mut stack = vec![(root, 0usize)];
        const SKIP: &[&str] = &[
            ".git",
            "node_modules",
            "target",
            "build",
            "dist",
            ".gradle",
            ".idea",
            "__pycache__",
            ".venv",
            "venv",
            ".next",
            "Pods",
        ];
        while let Some((dir, depth)) = stack.pop() {
            if out.len() >= limit || Instant::now() > deadline {
                break;
            }
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let path = e.path();
                let Ok(ft) = e.file_type() else { continue };
                if policy::classify(&path) == Classification::Denied || ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    if depth < 12 && !SKIP.contains(&name.as_str()) {
                        stack.push((path.clone(), depth + 1));
                    }
                    if name.to_lowercase().contains(&q) {
                        out.push(serde_json::json!({ "path": path.to_string_lossy(), "kind": "dir", "name": name }));
                    }
                } else if ft.is_file() {
                    if name.to_lowercase().contains(&q) {
                        out.push(serde_json::json!({ "path": path.to_string_lossy(), "kind": "file", "name": name }));
                    } else if content {
                        if let Some(hit) = content_hit(&path, &q) {
                            out.push(serde_json::json!({ "path": path.to_string_lossy(), "kind": "file", "name": name, "line": hit.0, "preview": hit.1 }));
                        }
                    }
                }
                if out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    // ---- uploads ----

    pub fn begin_upload(
        &self,
        device_id: &str,
        raw: &str,
        size: u64,
        sha256: Option<String>,
        overwrite: bool,
    ) -> Result<UploadView, FsError> {
        if size > MAX_UPLOAD_BYTES {
            return Err(FsError::TooLarge);
        }
        let (path, _) = policy::resolve_new(raw)?;
        if path.exists() && !overwrite {
            return Err(FsError::Conflict {
                current_sha256: hash_file(&path).ok(),
                current_text: None,
                suggested_copy: conflict_copy_name(&path),
            });
        }
        let id = crate::util::new_id();
        let temp = path.with_file_name(format!(
            ".{}.switchtether-upload-{}",
            path.file_name().unwrap_or_default().to_string_lossy(),
            &id[..8]
        ));
        std::fs::File::create(&temp)?;
        let now_ms = crate::util::now_ms();
        let expired_paths: Vec<PathBuf> = {
            let mut ups = self.uploads.lock();
            let mut stale = Vec::new();
            ups.retain(|_, u| {
                let guard = u.lock();
                let keep = guard.last_activity.elapsed() < UPLOAD_TTL;
                if !keep {
                    stale.push(guard.temp_path.clone());
                }
                keep
            });
            ups.insert(
                id.clone(),
                Arc::new(Mutex::new(UploadSession {
                    device_id: device_id.to_string(),
                    final_path: path.clone(),
                    temp_path: temp,
                    size,
                    received: 0,
                    sha256,
                    overwrite,
                    last_activity: Instant::now(),
                    updated_at_ms: now_ms,
                })),
            );
            stale
        };
        for p in expired_paths {
            let _ = std::fs::remove_file(p);
        }
        self.persist_uploads();
        Ok(UploadView {
            upload_id: id,
            path: path.to_string_lossy().into_owned(),
            size,
            received: 0,
            complete: size == 0,
        })
    }

    /// Current state of an in-progress upload (so a client can resume from `received` after a
    /// disconnect or process restart).
    pub fn upload_status(&self, device_id: &str, upload_id: &str) -> Option<UploadView> {
        let entry = self.uploads.lock().get(upload_id).cloned()?;
        let u = entry.lock();
        if u.device_id != device_id || u.last_activity.elapsed() >= UPLOAD_TTL {
            return None;
        }
        if !u.temp_path.is_file() {
            return None;
        }
        Some(UploadView {
            upload_id: upload_id.to_string(),
            path: u.final_path.to_string_lossy().into_owned(),
            size: u.size,
            received: u.received,
            complete: u.received == u.size,
        })
    }

    pub fn upload_chunk(
        &self,
        device_id: &str,
        upload_id: &str,
        offset: u64,
        data: &[u8],
    ) -> Result<UploadView, FsError> {
        use std::io::{Seek, SeekFrom, Write};
        let entry = self
            .uploads
            .lock()
            .get(upload_id)
            .cloned()
            .ok_or_else(|| FsError::Invalid("unknown upload".into()))?;
        let (mut view, finalize) = {
            let mut u = entry.lock();
            if u.device_id != device_id {
                return Err(FsError::Invalid("unknown upload".into()));
            }
            if offset != u.received {
                return Err(FsError::Invalid(format!("expected offset {}", u.received)));
            }
            if offset + data.len() as u64 > u.size {
                return Err(FsError::TooLarge);
            }
            let mut f = std::fs::OpenOptions::new().write(true).open(&u.temp_path)?;
            f.seek(SeekFrom::Start(offset))?;
            f.write_all(data)?;
            u.received += data.len() as u64;
            u.last_activity = Instant::now();
            u.updated_at_ms = crate::util::now_ms();
            let view = UploadView {
                upload_id: upload_id.to_string(),
                path: u.final_path.to_string_lossy().into_owned(),
                size: u.size,
                received: u.received,
                complete: false,
            };
            let finalize = if u.received == u.size {
                f.sync_all()?;
                Some((
                    u.temp_path.clone(),
                    u.final_path.clone(),
                    u.sha256.clone(),
                    u.overwrite,
                ))
            } else {
                None
            };
            (view, finalize)
        };
        if let Some((temp_path, final_path, sha256, overwrite)) = finalize {
            self.uploads.lock().remove(upload_id);
            self.persist_uploads();
            if let Some(expected) = &sha256 {
                let actual = hash_file(&temp_path)?;
                if !actual.eq_ignore_ascii_case(expected) {
                    let _ = std::fs::remove_file(&temp_path);
                    return Err(FsError::Invalid("checksum mismatch".into()));
                }
            }
            if final_path.exists() && !overwrite {
                let _ = std::fs::remove_file(&temp_path);
                return Err(FsError::Conflict {
                    current_sha256: hash_file(&final_path).ok(),
                    current_text: None,
                    suggested_copy: conflict_copy_name(&final_path),
                });
            }
            std::fs::rename(&temp_path, &final_path)?;
            view.complete = true;
        } else {
            self.persist_uploads();
        }
        Ok(view)
    }

    pub fn cancel_upload(&self, device_id: &str, upload_id: &str) {
        let removed = {
            let mut ups = self.uploads.lock();
            let owned = ups
                .get(upload_id)
                .is_some_and(|u| u.lock().device_id == device_id);
            if owned {
                ups.remove(upload_id)
            } else {
                None
            }
        };
        if let Some(u) = removed {
            let temp = u.lock().temp_path.clone();
            let _ = std::fs::remove_file(temp);
            self.persist_uploads();
        }
    }
}

/// Count visible direct children of `dir`, stopping early on `deadline` or `DIR_COUNT_CAP`.
fn count_dir_items(dir: &Path, show_hidden: bool, deadline: Instant) -> Option<u32> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut count = 0u32;
    for (i, e) in rd.enumerate() {
        if i % 64 == 0 && Instant::now() >= deadline {
            return None;
        }
        let Ok(e) = e else { continue };
        let path = e.path();
        if policy::classify(&path) == Classification::Denied {
            continue;
        }
        if !show_hidden {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            #[cfg(windows)]
            {
                if let Ok(m) = e.metadata() {
                    use std::os::windows::fs::MetadataExt;
                    if m.file_attributes() & 0x2 != 0 {
                        continue;
                    }
                }
            }
        }
        count += 1;
        if count >= DIR_COUNT_CAP {
            return Some(DIR_COUNT_CAP);
        }
    }
    Some(count)
}

trait MaxWith {
    fn max_with(self, other: Self) -> Self;
}
impl MaxWith for Classification {
    fn max_with(self, other: Self) -> Self {
        use Classification::*;
        match (self, other) {
            (Denied, _) | (_, Denied) => Denied,
            (Sensitive, _) | (_, Sensitive) => Sensitive,
            _ => Normal,
        }
    }
}

fn content_hit(path: &Path, q: &str) -> Option<(usize, String)> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > 1024 * 1024 || policy::classify(path) != Classification::Normal {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let (_, _, text) = decode_text(&bytes, None)?;
    for (i, line) in text.lines().enumerate() {
        if line.to_lowercase().contains(q) {
            return Some((i + 1, line.chars().take(200).collect()));
        }
    }
    None
}

pub fn hash_file(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

fn write_checked(
    path: &Path,
    bytes: &[u8],
    base: Option<&str>,
    create_only: bool,
) -> Result<WriteOutcome, FsError> {
    use std::io::Write;
    let exists = path.exists();
    if exists {
        if !path.is_file() {
            return Err(FsError::Invalid("target is not a regular file".into()));
        }
        let current = hash_file(path)?;
        let matches = base.is_some_and(|b| crate::util::ct_eq(&b.to_ascii_lowercase(), &current));
        if create_only || !matches {
            let current_text = std::fs::metadata(path)
                .ok()
                .filter(|m| m.len() <= DEFAULT_READ_LIMIT)
                .and_then(|_| std::fs::read(path).ok())
                .and_then(|b| decode_text(&b, None).map(|(_, _, t)| t));
            return Err(FsError::Conflict {
                current_sha256: Some(current),
                current_text,
                suggested_copy: conflict_copy_name(path),
            });
        }
    } else if base.is_some() {
        // The file was moved/deleted on the desktop since it was opened.
        return Err(FsError::Conflict {
            current_sha256: None,
            current_text: None,
            suggested_copy: conflict_copy_name(path),
        });
    }
    let dir = path
        .parent()
        .ok_or_else(|| FsError::Invalid("no parent".into()))?;
    let tmp = dir.join(format!(
        ".{}.switchtether-{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        &crate::util::new_id()[..8]
    ));
    let res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        if exists {
            if let Ok(m) = std::fs::metadata(path) {
                let _ = std::fs::set_permissions(&tmp, m.permissions());
            }
        }
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(FsError::Io(e));
    }
    Ok(WriteOutcome {
        path: path.to_string_lossy().into_owned(),
        sha256: crate::util::sha256_hex(bytes),
        size: bytes.len() as u64,
        created: !exists,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(dir: &Path, name: &str) -> String {
        policy::dunce_canonicalize(dir)
            .unwrap()
            .join(name)
            .to_string_lossy()
            .into_owned()
    }

    #[tokio::test]
    async fn write_read_conflict_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileService::new();
        let path = p(tmp.path(), "a.txt");
        // create
        let w = fs
            .write(WriteRequest {
                path: path.clone(),
                text: "hello\n".into(),
                base_sha256: None,
                encoding: None,
                bom: false,
                create_only: true,
            })
            .await
            .unwrap();
        assert!(w.created);
        let r = fs.read(&path, None, false, None).unwrap();
        assert_eq!(r.text.as_deref(), Some("hello\n"));
        assert_eq!(r.sha256, w.sha256);
        // desktop edits the file behind our back
        std::fs::write(&path, "desktop edit\n").unwrap();
        let err = fs
            .write(WriteRequest {
                path: path.clone(),
                text: "phone edit\n".into(),
                base_sha256: Some(r.sha256.clone()),
                encoding: None,
                bom: false,
                create_only: false,
            })
            .await
            .unwrap_err();
        match err {
            FsError::Conflict {
                current_text,
                suggested_copy,
                current_sha256,
            } => {
                assert_eq!(current_text.as_deref(), Some("desktop edit\n"));
                assert!(suggested_copy.contains("(phone "));
                assert!(current_sha256.is_some());
            }
            e => panic!("expected conflict, got {e:?}"),
        }
        // desktop content untouched
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "desktop edit\n");
        // write with the right base succeeds
        let cur = fs.read(&path, None, false, None).unwrap();
        fs.write(WriteRequest {
            path: path.clone(),
            text: "merged\n".into(),
            base_sha256: Some(cur.sha256),
            encoding: None,
            bom: false,
            create_only: false,
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "merged\n");
    }

    #[tokio::test]
    async fn create_only_never_overwrites() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileService::new();
        let path = p(tmp.path(), "b.txt");
        std::fs::write(&path, "x").unwrap();
        assert!(matches!(
            fs.write(WriteRequest {
                path: path.clone(),
                text: "y".into(),
                base_sha256: None,
                encoding: None,
                bom: false,
                create_only: true
            })
            .await,
            Err(FsError::Conflict { .. })
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x");
    }

    #[tokio::test]
    async fn deleted_file_is_a_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileService::new();
        let path = p(tmp.path(), "gone.txt");
        assert!(matches!(
            fs.write(WriteRequest {
                path,
                text: "y".into(),
                base_sha256: Some("00".into()),
                encoding: None,
                bom: false,
                create_only: false
            })
            .await,
            Err(FsError::Conflict { .. })
        ));
    }

    #[test]
    fn encodings_roundtrip() {
        let utf16 = encode_text("héllo 中文", Some("utf-16le"), true).unwrap();
        let (enc, bom, text) = decode_text(&utf16, None).unwrap();
        assert_eq!(
            (enc.as_str(), bom, text.as_str()),
            ("utf-16le", true, "héllo 中文")
        );
        let gbk = encode_text("中文", Some("gbk"), false).unwrap();
        assert!(decode_text(&gbk, None).is_none()); // not valid UTF-8 → binary unless hinted
        let (_, _, t) = decode_text(&gbk, Some("gbk")).unwrap();
        assert_eq!(t, "中文");
        assert!(decode_text(b"\x00\x01\x02", None).is_none());
    }

    #[test]
    fn list_hides_denied_and_hidden() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("visible.rs"), "fn main(){}").unwrap();
        std::fs::write(tmp.path().join(".hidden"), "").unwrap();
        std::fs::write(tmp.path().join(".env"), "A=1").unwrap();
        std::fs::write(tmp.path().join("id_ed25519"), "key").unwrap();
        let fs = FileService::new();
        let root = p(tmp.path(), "");
        let l = fs.list(&root, false).unwrap();
        let names: Vec<_> = l.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["visible.rs"]);
        assert_eq!(l.blocked, 1);
        let l = fs.list(&root, true).unwrap();
        let env = l.entries.iter().find(|e| e.name == ".env").unwrap();
        assert!(env.sensitive);
        // sensitive read requires opt-in
        assert!(fs.read(&env.path, None, false, None).is_err());
        assert!(fs.read(&env.path, None, true, None).is_ok());
        // denied file is never readable
        assert!(fs
            .read(&p(tmp.path(), "id_ed25519"), None, true, None)
            .is_err());
    }

    #[test]
    fn chunked_upload_with_checksum() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = FileService::new();
        let path = p(tmp.path(), "up.bin");
        let data = b"0123456789abcdef".repeat(100);
        let sha = crate::util::sha256_hex(&data);
        let u = fs
            .begin_upload("d", &path, data.len() as u64, Some(sha), false)
            .unwrap();
        let v = fs.upload_chunk("d", &u.upload_id, 0, &data[..800]).unwrap();
        assert!(!v.complete);
        assert!(fs
            .upload_chunk("other", &u.upload_id, 800, &data[800..])
            .is_err());
        assert!(fs.upload_chunk("d", &u.upload_id, 0, &data[800..]).is_err());
        let v = fs
            .upload_chunk("d", &u.upload_id, 800, &data[800..])
            .unwrap();
        assert!(v.complete);
        assert_eq!(std::fs::read(&path).unwrap(), data);
    }

    #[test]
    fn search_finds_names_and_content() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("src/node_modules")).unwrap();
        std::fs::write(tmp.path().join("src/lib.rs"), "pub fn needle_fn() {}").unwrap();
        std::fs::write(tmp.path().join("src/node_modules/needle.js"), "").unwrap();
        let fs = FileService::new();
        let root = p(tmp.path(), "");
        let r = fs.search(&root, "lib", false, 10).unwrap();
        assert_eq!(r.len(), 1);
        let r = fs.search(&root, "needle_fn", true, 10).unwrap();
        assert_eq!(r[0]["line"], 1);
        // node_modules skipped
        let r = fs.search(&root, "needle.js", false, 10).unwrap();
        assert!(r.is_empty());
    }

    #[test]
    fn folder_item_counts_thumbnails_and_resumable_uploads() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("a.txt"), "1").unwrap();
        std::fs::write(sub.join("b.txt"), "2").unwrap();
        std::fs::write(sub.join(".secret_hidden"), "3").unwrap();

        let fs = FileService::new();
        let l = fs.list(&p(tmp.path(), ""), false).unwrap();
        let sub_entry = l.entries.iter().find(|e| e.name == "sub").unwrap();
        assert_eq!(sub_entry.item_count, Some(2));
        let l_hidden = fs.list(&p(tmp.path(), ""), true).unwrap();
        let sub_entry_hidden = l_hidden.entries.iter().find(|e| e.name == "sub").unwrap();
        assert_eq!(sub_entry_hidden.item_count, Some(3));

        // Thumbnail generation + cache hit.
        let img_path = tmp.path().join("pic.png");
        let img = image::RgbImage::from_pixel(320, 160, image::Rgb([40, 120, 200]));
        img.save(&img_path).unwrap();
        let (bytes1, mime1, etag1) = fs.thumbnail(&p(tmp.path(), "pic.png"), 128, 128).unwrap();
        assert_eq!(mime1, "image/jpeg");
        assert!(!bytes1.is_empty());
        let decoded = image::load_from_memory(&bytes1).unwrap();
        assert!(decoded.width() <= 128 && decoded.height() <= 128);
        let (bytes2, mime2, etag2) = fs.thumbnail(&p(tmp.path(), "pic.png"), 128, 128).unwrap();
        assert_eq!((bytes1, mime1, etag1), (bytes2, mime2, etag2));

        // Resumable upload persists across FileService reload.
        let state_file = tmp.path().join("uploads.json");
        fs.set_uploads_file(state_file.clone());
        let target = p(tmp.path(), "resumed.bin");
        let data = b"abcdefghij".repeat(50);
        let u = fs
            .begin_upload("dev1", &target, data.len() as u64, None, false)
            .unwrap();
        let v1 = fs
            .upload_chunk("dev1", &u.upload_id, 0, &data[..200])
            .unwrap();
        assert_eq!(v1.received, 200);
        assert!(!v1.complete);

        let fs2 = FileService::new();
        fs2.set_uploads_file(state_file);
        let st = fs2.upload_status("dev1", &u.upload_id).unwrap();
        assert_eq!(st.received, 200);
        assert!(fs2.upload_status("other", &u.upload_id).is_none());
        let v2 = fs2
            .upload_chunk("dev1", &u.upload_id, 200, &data[200..])
            .unwrap();
        assert!(v2.complete);
        assert_eq!(std::fs::read(&target).unwrap(), data);
        assert!(fs2.upload_status("dev1", &u.upload_id).is_none());
    }
}
