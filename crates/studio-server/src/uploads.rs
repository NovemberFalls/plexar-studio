//! The upload cache behind `POST /api/upload`, `GET /api/upload/{name}` and
//! `DELETE /api/upload` (contract server-routes.md s2). One per-process temp
//! directory; a 200 MB quota that EVICTS the oldest files rather than refusing.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::m3_support::lock;

pub const MAX_FILE_SIZE: u64 = 50 * 1024 * 1024;
pub const MAX_UPLOAD_DIR_SIZE: u64 = 200 * 1024 * 1024;
pub const ALLOWED_EXTENSIONS: [&str; 44] = [
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".txt", ".md", ".csv", ".json", ".xml", ".yaml", ".yml", ".py",
    ".js", ".ts", ".tsx", ".jsx", ".rs", ".go", ".java", ".c", ".cpp", ".h", ".hpp", ".cs", ".rb", ".php", ".sh",
    ".bash", ".zsh", ".sql", ".html", ".css", ".scss", ".toml", ".ini", ".cfg", ".env", ".lua", ".kt", ".swift", ".r",
    ".pdf",
];
/// Thumbnails only. No SVG: it carries script.
pub const PREVIEWABLE: [&str; 5] = [".png", ".jpg", ".jpeg", ".gif", ".webp"];

/// Python's `ALLOWED_EXTENSIONS`, exactly.
pub fn allowed(ext: &str) -> bool {
    ALLOWED_EXTENSIONS.contains(&ext)
}

pub struct Uploads {
    dir: PathBuf,
    /// Running byte total; the lock also serialises quota-check-and-write.
    size: Mutex<u64>,
    _temp: Option<tempfile::TempDir>,
}

/// `Path(name).suffix.lower()`.
pub fn suffix_lower(name: &str) -> String {
    let base = Path::new(name).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    match base.rfind('.') {
        Some(i) if i > 0 && i + 1 < base.len() => base[i..].to_lowercase(),
        _ => String::new(),
    }
}

/// `Path(name).name`: the last component, either separator.
pub fn bare_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    if last == "." || last == ".." { String::new() } else { last.to_string() }
}

impl Uploads {
    /// A fresh per-process temp dir, removed when this value drops.
    pub fn new_temp() -> std::io::Result<Uploads> {
        let t = tempfile::Builder::new().prefix("plexar_studio_rust_uploads_").tempdir()?;
        crate::temp_sweep::mark_owner(t.path());
        Ok(Uploads { dir: t.path().to_path_buf(), size: Mutex::new(0), _temp: Some(t) })
    }

    /// For tests: an existing directory (not removed).
    pub fn at(dir: &Path) -> Uploads {
        let total = files_by_mtime(dir).iter().map(|(_, _, s)| s).sum();
        Uploads { dir: dir.to_path_buf(), size: Mutex::new(total), _temp: None }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `_save_one_upload`: (saved path, error), exactly one set. BLOCKING.
    pub fn save(&self, filename: &str, content: &[u8]) -> Result<String, String> {
        let ext = suffix_lower(filename);
        if !allowed(&ext) {
            return Err(format!("Rejected '{filename}': unsupported file type '{ext}'"));
        }
        let n = content.len() as u64;
        if n > MAX_FILE_SIZE {
            return Err(format!("Rejected '{filename}': exceeds 50MB limit"));
        }
        let stripped = match bare_name(filename) {
            s if s.is_empty() => "upload".to_string(),
            s => s,
        };
        let mut size = lock(&self.size);
        self.evict_locked(&mut size, n);
        if *size + n > MAX_UPLOAD_DIR_SIZE {
            return Err(format!(
                "Rejected '{filename}': upload cache is full and could not be cleared. Restart Plexar Studio to reset it."
            ));
        }
        let safe = format!("{}_{stripped}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let dest = self.dir.join(safe);
        std::fs::write(&dest, content).map_err(|e| format!("Rejected '{filename}': {e}"))?;
        *size += n;
        Ok(dest.to_string_lossy().to_string())
    }

    fn evict_locked(&self, size: &mut u64, needed: u64) {
        if *size + needed <= MAX_UPLOAD_DIR_SIZE {
            return;
        }
        let mut freed = 0;
        for (p, _, s) in files_by_mtime(&self.dir) {
            if *size + needed <= MAX_UPLOAD_DIR_SIZE {
                break;
            }
            if std::fs::remove_file(&p).is_ok() {
                *size = size.saturating_sub(s);
                freed += 1;
            }
        }
        if freed > 0 {
            tracing::info!(target: "studio.server", "Upload cache: evicted {freed} oldest file(s) to fit {needed} bytes (now {}/{MAX_UPLOAD_DIR_SIZE})", *size);
        }
    }

    /// `GET /api/upload/{name}`: the servable file, or None (always a 404).
    pub fn servable(&self, name: &str) -> Option<(PathBuf, String)> {
        let candidate = bare_name(name);
        if candidate.is_empty() {
            return None;
        }
        let root = std::fs::canonicalize(&self.dir).ok()?;
        let target = std::fs::canonicalize(self.dir.join(&candidate)).ok()?;
        if !target.starts_with(&root) || !target.is_file() {
            return None;
        }
        let ext = suffix_lower(&target.to_string_lossy());
        PREVIEWABLE.contains(&ext.as_str()).then_some((target, candidate))
    }

    /// `DELETE /api/upload?keep=`: (deleted, kept, quota_bytes). BLOCKING.
    pub fn clear(&self, keep: i64) -> (usize, usize, u64) {
        let mut size = lock(&self.size);
        let files = files_by_mtime(&self.dir);
        let n = files.len();
        let cut = if keep > 0 { n.saturating_sub(keep as usize) } else { n };
        let mut deleted = 0;
        for (p, _, _) in &files[..cut] {
            match std::fs::remove_file(p) {
                Ok(()) => deleted += 1,
                Err(e) => tracing::debug!(target: "studio.server", "Failed to delete upload file {}: {e}", p.display()),
            }
        }
        *size = files_by_mtime(&self.dir).iter().map(|(_, _, s)| s).sum();
        (deleted, n - deleted, *size)
    }
}

fn files_by_mtime(dir: &Path) -> Vec<(PathBuf, std::time::SystemTime, u64)> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                // The ownership marker is not an upload (never counted or cleared).
                .filter(|e| e.file_name() != crate::temp_sweep::OWNER_MARKER)
                .filter_map(|e| {
                    let md = e.metadata().ok()?;
                    md.is_file().then(|| (e.path(), md.modified().unwrap_or(std::time::UNIX_EPOCH), md.len()))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|f| f.1);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_rejects_and_strips() {
        let d = tempfile::tempdir().unwrap();
        let u = Uploads::at(d.path());
        assert_eq!(u.save("evil.exe", b"x").unwrap_err(), "Rejected 'evil.exe': unsupported file type '.exe'");
        assert_eq!(u.save("noext", b"x").unwrap_err(), "Rejected 'noext': unsupported file type ''");
        let p = u.save("../../etc/x.PNG", b"img").unwrap();
        let saved = Path::new(&p);
        assert_eq!(saved.parent().unwrap(), d.path());
        assert!(saved.file_name().unwrap().to_string_lossy().ends_with("_x.PNG"));
        let big = vec![0u8; (MAX_FILE_SIZE + 1) as usize];
        assert_eq!(u.save("a.txt", &big).unwrap_err(), "Rejected 'a.txt': exceeds 50MB limit");
    }

    #[test]
    fn eviction_takes_oldest_first_instead_of_refusing() {
        let d = tempfile::tempdir().unwrap();
        let u = Uploads::at(d.path());
        let chunk = vec![1u8; 45 * 1024 * 1024];
        let first = u.save("a.txt", &chunk).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        for n in ["b.txt", "c.txt", "d.txt"] {
            u.save(n, &chunk).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let fifth = u.save("e.txt", &chunk).unwrap();
        assert!(!Path::new(&first).exists(), "oldest evicted");
        assert!(Path::new(&fifth).exists());
        let (_, _, quota) = u.clear(100);
        assert_eq!(quota, 4 * 45 * 1024 * 1024, "quota total stays truthful");
    }

    #[test]
    fn serve_only_images_inside_the_dir() {
        let d = tempfile::tempdir().unwrap();
        let u = Uploads::at(d.path());
        let png = u.save("p.png", b"png").unwrap();
        let name = Path::new(&png).file_name().unwrap().to_string_lossy().to_string();
        assert!(u.servable(&name).is_some());
        assert!(u.servable(&format!("../../{name}")).is_some(), "traversal degrades to the bare name");
        let svg = u.save("s.svg", b"<svg/>").unwrap();
        assert!(u.servable(&Path::new(&svg).file_name().unwrap().to_string_lossy()).is_none());
        assert!(u.servable("missing.png").is_none());
        assert!(u.servable("").is_none());
        let (deleted, kept, _) = u.clear(1);
        assert_eq!((deleted, kept), (1, 1));
        assert_eq!(u.clear(0).0, 1);
    }
}
