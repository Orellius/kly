use notify::{Config, Event, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::UNIX_EPOCH;

const DEFAULT_CACHE_MB: usize = 128;
const MAX_SINGLE_FILE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FileKey {
    dev: u64,
    ino: u64,
}

struct CachedFile {
    path: PathBuf,
    mtime_nanos: u128,
    size: u64,
    bytes: Arc<Vec<u8>>,
    last_used: AtomicU64,
}

struct CacheInner {
    entries: HashMap<FileKey, CachedFile>,
    path_to_key: HashMap<PathBuf, FileKey>,
    lru: VecDeque<(FileKey, u64)>,
    total_bytes: usize,
    max_bytes: usize,
    disabled: bool,
    watched_roots: HashSet<PathBuf>,
    watcher: Option<RecommendedWatcher>,
}

pub struct WorkspaceCache {
    inner: Arc<RwLock<CacheInner>>,
    clock: AtomicU64,
}

impl WorkspaceCache {
    pub fn global() -> &'static WorkspaceCache {
        static GLOBAL: OnceLock<WorkspaceCache> = OnceLock::new();
        GLOBAL.get_or_init(WorkspaceCache::new)
    }

    pub fn new() -> Self {
        let disabled = std::env::var("KLY_NO_CACHE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let mb = std::env::var("KLY_CACHE_MB")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(DEFAULT_CACHE_MB);

        let inner = Arc::new(RwLock::new(CacheInner {
            entries: HashMap::new(),
            path_to_key: HashMap::new(),
            lru: VecDeque::new(),
            total_bytes: 0,
            max_bytes: mb.saturating_mul(1024 * 1024),
            disabled,
            watched_roots: HashSet::new(),
            watcher: None,
        }));

        if !disabled {
            let weak = Arc::downgrade(&inner);
            if let Ok(watcher) = RecommendedWatcher::new(
                move |res: notify::Result<Event>| {
                    if let Ok(event) = res {
                        if let Some(arc) = weak.upgrade() {
                            let mut guard = arc.write();
                            for p in event.paths {
                                guard.invalidate_path(&p);
                            }
                        }
                    }
                },
                Config::default(),
            ) {
                inner.write().watcher = Some(watcher);
            }
        }

        Self {
            inner,
            clock: AtomicU64::new(1),
        }
    }

    pub fn watch_root(&self, root: &Path) {
        {
            let guard = self.inner.read();
            if guard.disabled || guard.watched_roots.contains(root) {
                return;
            }
        }
        let mut guard = self.inner.write();
        if guard.disabled || guard.watched_roots.contains(root) {
            return;
        }
        if let Some(ref mut w) = guard.watcher {
            if w.watch(root, RecursiveMode::Recursive).is_ok() {
                guard.watched_roots.insert(root.to_path_buf());
            }
        }
    }

    pub fn invalidate(&self, path: &Path) {
        let mut guard = self.inner.write();
        guard.invalidate_path(path);
    }

    pub fn read_bytes(&self, path: &Path) -> std::io::Result<Arc<Vec<u8>>> {
        let meta = std::fs::metadata(path)?;
        if meta.len() as usize > MAX_SINGLE_FILE_BYTES {
            return Ok(Arc::new(std::fs::read(path)?));
        }

        let key = FileKey {
            dev: meta.dev(),
            ino: meta.ino(),
        };
        let mtime_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let size = meta.len();

        {
            let guard = self.inner.read();
            if !guard.disabled {
                if let Some(entry) = guard.entries.get(&key) {
                    if entry.mtime_nanos == mtime_nanos && entry.size == size {
                        let seq = self.clock.fetch_add(1, Ordering::Relaxed);
                        entry.last_used.store(seq, Ordering::Relaxed);
                        return Ok(Arc::clone(&entry.bytes));
                    }
                }
            }
        }

        let raw = Arc::new(std::fs::read(path)?);
        let seq = self.clock.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.inner.write();
        if !guard.disabled && guard.max_bytes > 0 {
            guard.insert(path.to_path_buf(), key, mtime_nanos, size, Arc::clone(&raw), seq);
        }
        Ok(raw)
    }

    pub fn stats(&self) -> (usize, usize) {
        let guard = self.inner.read();
        (guard.entries.len(), guard.total_bytes)
    }
}

impl Default for WorkspaceCache {
    fn default() -> Self {
        Self::new()
    }
}

impl CacheInner {
    fn invalidate_path(&mut self, path: &Path) {
        if let Some(key) = self.path_to_key.remove(path) {
            if let Some(old) = self.entries.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes.len());
            }
        }
    }

    fn insert(
        &mut self,
        path: PathBuf,
        key: FileKey,
        mtime_nanos: u128,
        size: u64,
        bytes: Arc<Vec<u8>>,
        seq: u64,
    ) {
        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes.len());
            if self.path_to_key.get(&old.path) == Some(&key) {
                self.path_to_key.remove(&old.path);
            }
        }
        let len = bytes.len();
        let mut spins = 0usize;
        let max_spins = self.lru.len().saturating_mul(2).max(16);
        while self.total_bytes + len > self.max_bytes && spins < max_spins {
            spins += 1;
            let Some((evict_key, recorded_seq)) = self.lru.pop_front() else {
                break;
            };
            let Some(entry) = self.entries.get(&evict_key) else {
                continue;
            };
            let actual_seq = entry.last_used.load(Ordering::Relaxed);
            if actual_seq > recorded_seq {
                self.lru.push_back((evict_key, actual_seq));
                continue;
            }
            if let Some(evicted) = self.entries.remove(&evict_key) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes.len());
                if self.path_to_key.get(&evicted.path) == Some(&evict_key) {
                    self.path_to_key.remove(&evicted.path);
                }
            }
        }
        self.total_bytes += len;
        self.path_to_key.insert(path.clone(), key);
        self.entries.insert(
            key,
            CachedFile {
                path,
                mtime_nanos,
                size,
                bytes,
                last_used: AtomicU64::new(seq),
            },
        );
        self.lru.push_back((key, seq));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_eviction_cleans_path_to_key_and_preserves_hot_entry() {
        let dir = std::env::temp_dir().join(format!(
            "kly-cache-lru-{}",
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let f1 = dir.join("a.txt");
        let f2 = dir.join("b.txt");
        let f3 = dir.join("c.txt");
        std::fs::write(&f1, vec![b'a'; 64]).expect("write f1");
        std::fs::write(&f2, vec![b'b'; 64]).expect("write f2");
        std::fs::write(&f3, vec![b'c'; 64]).expect("write f3");

        let cache = WorkspaceCache {
            inner: Arc::new(RwLock::new(CacheInner {
                entries: HashMap::new(),
                path_to_key: HashMap::new(),
                lru: VecDeque::new(),
                total_bytes: 0,
                max_bytes: 128,
                disabled: false,
                watched_roots: HashSet::new(),
                watcher: None,
            })),
            clock: AtomicU64::new(1),
        };

        let _ = cache.read_bytes(&f1).expect("read f1");
        let _ = cache.read_bytes(&f2).expect("read f2");
        // Touch f1 so f2 becomes the LRU victim.
        let _ = cache.read_bytes(&f1).expect("touch f1");
        // Reading f3 must evict f2 and remove f2 from path_to_key.
        let _ = cache.read_bytes(&f3).expect("read f3");

        let guard = cache.inner.read();
        assert_eq!(guard.entries.len(), 2);
        assert_eq!(guard.path_to_key.len(), 2);
        assert!(guard.path_to_key.contains_key(&f1));
        assert!(!guard.path_to_key.contains_key(&f2));
        assert!(guard.path_to_key.contains_key(&f3));
        drop(guard);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
