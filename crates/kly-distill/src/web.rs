use crate::output::{contains_ignore_ascii_case, smart_digest, truncate_utf8_safe};
use crate::ssrf::validate_url_and_resolve;
use anyhow::{bail, Context, Result};
use futures_util_compat::read_capped;
use reqwest::header::{ETAG, IF_NONE_MATCH};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::hash_map::RandomState;
use std::fmt::Write as _;
use std::fs::File;
use std::hash::{BuildHasher as _, Hasher as _};
use std::io::{self, BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const CACHE_TTL_SECS: u64 = 3600;

#[derive(Debug, Clone)]
pub struct FetchOptions {
    pub url: String,
    pub query: Option<String>,
    pub section: Option<String>,
    pub find: Option<String>,
    pub lines: Option<(usize, usize)>,
    pub fresh: bool,
    pub allow_localhost: bool,
    pub max_bytes: usize,
    pub cache_dir: Option<PathBuf>,
}

impl FetchOptions {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            query: None,
            section: None,
            find: None,
            lines: None,
            fresh: false,
            allow_localhost: true,
            max_bytes: 8_800,
            cache_dir: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FetchResponse {
    pub url: String,
    pub status: u16,
    pub from_cache: bool,
    pub raw_bytes: usize,
    pub text: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedPage {
    url: String,
    etag: Option<String>,
    fetched_at: u64,
    markdown: String,
    raw_bytes: usize,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn default_cache_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home).join("Library/Caches/kly/web")
    } else {
        std::env::temp_dir().join("kly-web-cache")
    }
}

fn cache_file_path(cache_dir: &Path, url: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(url.as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    cache_dir.join(format!("{digest}.json"))
}

fn shared_http_client() -> Result<&'static reqwest::Client> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    match CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .user_agent("kly/0.1 (+https://github.com/Orellius/kly)")
            .build()
            .map_err(|e| e.to_string())
    }) {
        Ok(c) => Ok(c),
        Err(e) => bail!("failed to build HTTP client: {e}"),
    }
}

async fn read_cached_page(cache_path: PathBuf) -> Option<CachedPage> {
    tokio::task::spawn_blocking(move || {
        let file = File::open(&cache_path).ok()?;
        serde_json::from_reader(BufReader::new(file)).ok()
    })
    .await
    .ok()
    .flatten()
}

static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_temp_suffix() -> u64 {
    let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.write_u64(seq);
    hasher.write_u128(nanos);
    hasher.finish()
}

fn create_exclusive_temp(dir: &Path, name: &str) -> io::Result<(PathBuf, File)> {
    let tmp_path = dir.join(name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(&tmp_path)?;
    Ok((tmp_path, file))
}

fn write_json_atomic<T: Serialize>(target: &Path, entry: &T) -> io::Result<()> {
    let parent = target.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "atomic write target has no parent")
    })?;
    std::fs::create_dir_all(parent)?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("cache.json");

    // Create with O_EXCL outside cleanup so an unowned AlreadyExists path is never unlinked.
    let (tmp_path, file) = {
        let mut created = None;
        for _ in 0..16 {
            let candidate = format!(".{file_name}.{:016x}.tmp", next_temp_suffix());
            match create_exclusive_temp(parent, &candidate) {
                Ok(pair) => {
                    created = Some(pair);
                    break;
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        created.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "failed to allocate unique temp cache file after 16 attempts",
            )
        })?
    };

    let write_res = (|| -> io::Result<()> {
        let mut writer = BufWriter::new(file);
        serde_json::to_writer(&mut writer, entry).map_err(io::Error::from)?;
        writer.into_inner().map_err(io::Error::from)?.sync_all()
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&tmp_path, target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    let _ = File::open(parent).and_then(|dir| dir.sync_all());
    Ok(())
}

async fn write_cached_page(_cache_dir: PathBuf, cache_path: PathBuf, entry: CachedPage) {
    let _ = tokio::task::spawn_blocking(move || {
        let _ = write_json_atomic(&cache_path, &entry);
    })
    .await;
}

pub async fn fetch_url(opts: FetchOptions) -> Result<FetchResponse> {
    let parsed = Url::parse(&opts.url).with_context(|| format!("invalid URL: '{}'", opts.url))?;
    let cache_dir = opts.cache_dir.clone().unwrap_or_else(default_cache_dir);
    let cache_path = cache_file_path(&cache_dir, parsed.as_str());

    let cached: Option<CachedPage> = read_cached_page(cache_path.clone()).await;

    // Fast path: warm cache hit within TTL
    if !opts.fresh {
        if let Some(ref entry) = cached {
            if now_secs().saturating_sub(entry.fetched_at) < CACHE_TTL_SECS {
                let text = format_fetched_content(&entry.markdown, &opts, true);
                return Ok(FetchResponse {
                    url: entry.url.clone(),
                    status: 200,
                    from_cache: true,
                    raw_bytes: entry.raw_bytes,
                    text,
                });
            }
        }
    }

    let client = shared_http_client()?;

    let mut current_url = parsed;
    let initial_host = current_url.host_str().map(|s| s.to_ascii_lowercase());
    let mut redirects = 0usize;

    let (final_url, status, etag_out, markdown, raw_bytes) = loop {
        // Only allow localhost on initial direct fetch; cross-origin redirects never allow localhost.
        let allow_local = opts.allow_localhost
            && (redirects == 0
                || current_url.host_str().map(|s| s.to_ascii_lowercase()) == initial_host);
        validate_url_and_resolve(&current_url, allow_local).await?;

        let mut req = client.get(current_url.clone());
        if redirects == 0 {
            if let Some(ref entry) = cached {
                if let Some(ref et) = entry.etag {
                    req = req.header(IF_NONE_MATCH, et);
                }
            }
        }

        let resp = req
            .send()
            .await
            .with_context(|| format!("HTTP GET failed for {}", current_url))?;
        let status_code = resp.status();

        if status_code.as_u16() == 304 {
            if let Some(mut entry) = cached {
                entry.fetched_at = now_secs();
                let text = format_fetched_content(&entry.markdown, &opts, true);
                let url_out = entry.url.clone();
                let raw_out = entry.raw_bytes;
                write_cached_page(cache_dir, cache_path, entry).await;
                return Ok(FetchResponse {
                    url: url_out,
                    status: 304,
                    from_cache: true,
                    raw_bytes: raw_out,
                    text,
                });
            }
        }

        if status_code.is_redirection() {
            redirects += 1;
            if redirects > MAX_REDIRECTS {
                bail!("too many redirects (max {MAX_REDIRECTS})");
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .context("redirect missing Location header")?;
            current_url = current_url
                .join(loc)
                .with_context(|| format!("invalid redirect location '{loc}'"))?;
            continue;
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let etag = resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        let bytes = read_capped(resp, MAX_TEXT_BYTES).await?;
        let raw_len = bytes.len();

        // NUL-byte binary guard in first 8 KB
        let check_len = raw_len.min(8192);
        if memchr::memchr(0, &bytes[..check_len]).is_some() {
            bail!("binary response detected ({raw_len} bytes, content-type: '{content_type}')");
        }

        let body_str = String::from_utf8(bytes)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        let md = if content_type.contains("html")
            || body_str.trim_start().starts_with("<!DOCTYPE")
            || body_str.trim_start().starts_with("<html")
        {
            htmd::convert(&body_str).unwrap_or(body_str)
        } else {
            body_str
        };

        break (current_url.to_string(), status_code.as_u16(), etag, md, raw_len);
    };

    // Format before moving markdown into cache writer (avoids cloning up to 2 MB).
    let text = format_fetched_content(&markdown, &opts, false);

    let entry = CachedPage {
        url: final_url.clone(),
        etag: etag_out,
        fetched_at: now_secs(),
        markdown,
        raw_bytes,
    };
    write_cached_page(cache_dir, cache_path, entry).await;

    Ok(FetchResponse {
        url: final_url,
        status,
        from_cache: false,
        raw_bytes,
        text,
    })
}

fn count_lines_fast(s: &str) -> usize {
    if s.is_empty() {
        return 0;
    }
    let bytes = s.as_bytes();
    let newlines = memchr::memchr_iter(b'\n', bytes).count();
    if bytes.last() == Some(&b'\n') {
        newlines
    } else {
        newlines + 1
    }
}

fn format_fetched_content(markdown: &str, opts: &FetchOptions, from_cache: bool) -> String {
    if let Some((start, end)) = opts.lines {
        let total = count_lines_fast(markdown);
        let s = start.max(1);
        let e = end.min(total);
        if s > e || total == 0 {
            return format!("[lines {s}-{e} out of range (total {total} lines)]");
        }
        let mut out = format!("[fetch lines L{s}-L{e} of {total} | cache={from_cache}]\n");
        for (i, line) in markdown.lines().skip(s - 1).take(e - s + 1).enumerate() {
            let _ = writeln!(out, "L{}: {line}", s + i);
        }
        return truncate_utf8_safe(&out, opts.max_bytes);
    }

    if let Some(ref sec) = opts.section {
        let mut total = 0usize;
        let mut start_idx: Option<usize> = None;
        let mut heading_level = 0usize;
        let mut end_idx: Option<usize> = None;
        let mut section_lines: Vec<(usize, &str)> = Vec::new();

        for (idx, line) in markdown.lines().enumerate() {
            total = idx + 1;
            if start_idx.is_some() {
                if end_idx.is_none() {
                    let t = line.trim_start();
                    if t.starts_with('#') {
                        let lvl = t.bytes().take_while(|&b| b == b'#').count();
                        if lvl <= heading_level {
                            end_idx = Some(idx);
                            continue;
                        }
                    }
                    section_lines.push((idx + 1, line));
                }
            } else {
                let t = line.trim_start();
                if t.starts_with('#') && contains_ignore_ascii_case(t, sec) {
                    start_idx = Some(idx);
                    heading_level = t.bytes().take_while(|&b| b == b'#').count();
                    section_lines.push((idx + 1, line));
                }
            }
        }

        if let Some(s_idx) = start_idx {
            let e_idx = end_idx.unwrap_or(total);
            let mut out = format!(
                "[fetch section '{}' L{}-L{} | cache={from_cache}]\n",
                sec,
                s_idx + 1,
                e_idx
            );
            for (ln, line) in section_lines {
                let _ = writeln!(out, "L{ln}: {line}");
            }
            return truncate_utf8_safe(&out, opts.max_bytes);
        }
        return format!("[section '{sec}' not found in {total} lines]");
    }

    if let Some(ref needle) = opts.find.as_ref().or(opts.query.as_ref()) {
        let terms: Vec<&str> = needle.split_whitespace().collect();
        let mut hits: Vec<String> = Vec::new();
        let mut total = 0usize;
        for (idx, line) in markdown.lines().enumerate() {
            total = idx + 1;
            if hits.len() < 60 && terms.iter().all(|t| contains_ignore_ascii_case(line, t)) {
                hits.push(format!("L{}: {}", idx + 1, line.trim()));
            }
        }
        let body = if hits.is_empty() {
            format!("[no matches for '{needle}' in {total} lines]")
        } else {
            format!(
                "[fetch matches ({}) for '{needle}' | cache={from_cache}]\n{}",
                hits.len(),
                hits.join("\n")
            )
        };
        return truncate_utf8_safe(&body, opts.max_bytes);
    }

    smart_digest(markdown, opts.max_bytes, Some(&opts.url), None).text
}

mod futures_util_compat {
    use anyhow::{bail, Context, Result};

    pub async fn read_capped(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        while let Some(chunk) = resp.chunk().await.context("failed reading HTTP body")? {
            if buf.len() + chunk.len() > max_bytes {
                bail!("response exceeded max cap of {max_bytes} bytes");
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn fetch_distills_caches_and_blocks_ssrf_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            for _ in 0..4 {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut req_buf = [0u8; 2048];
                    let n = sock.read(&mut req_buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&req_buf[..n]);
                    if req_str.starts_with("GET /ssrf ") {
                        let resp = "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if req_str.contains("If-None-Match: \"v1\"") {
                        let resp = "HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nContent-Length: 0\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let mut body = String::from("<html><body><h1>Guide</h1>");
                        for i in 0..1200 {
                            if i == 600 {
                                body.push_str("<h2>Authentication</h2><p>Use Bearer tokens for API calls.</p>");
                            } else {
                                body.push_str(&format!("<p>Paragraph {i} filler documentation text here.</p>"));
                            }
                        }
                        body.push_str("</body></html>");
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nETag: \"v1\"\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                }
            }
        });

        let tmp_cache = std::env::temp_dir().join(format!("kly-test-web-{port}"));
        let _ = std::fs::remove_dir_all(&tmp_cache);

        // 1. Initial fetch distills large HTML under 8.8 KB
        let mut opts = FetchOptions::new(format!("http://127.0.0.1:{port}/doc"));
        opts.cache_dir = Some(tmp_cache.clone());
        let res = fetch_url(opts).await.expect("initial fetch");
        assert!(!res.from_cache);
        assert!(res.text.len() <= 8_800);
        assert!(res.text.contains("Authentication"), "map missing heading:\n{}", res.text);

        // 2. Second fetch hits warm cache and retrieves exact section
        let mut opts2 = FetchOptions::new(format!("http://127.0.0.1:{port}/doc"));
        opts2.cache_dir = Some(tmp_cache.clone());
        opts2.section = Some("Authentication".into());
        let res2 = fetch_url(opts2).await.expect("cached section fetch");
        assert!(res2.from_cache);
        assert!(res2.text.contains("Bearer tokens"));

        // 3. SSRF redirect to 169.254.169.254 is blocked
        let mut opts3 = FetchOptions::new(format!("http://127.0.0.1:{port}/ssrf"));
        opts3.cache_dir = Some(tmp_cache.clone());
        let err = fetch_url(opts3).await.expect_err("expected SSRF block");
        assert!(err.to_string().contains("SSRF blocked"), "unexpected err: {err}");

        let _ = std::fs::remove_dir_all(&tmp_cache);
    }

    #[test]
    fn write_json_atomic_replaces_cleanly_and_preserves_target_on_error() {
        let dir = std::env::temp_dir().join(format!("kly-test-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("entry.json");
        let entry = CachedPage {
            url: "https://example.com".into(),
            raw_bytes: 5,
            markdown: "hello".into(),
            etag: None,
            fetched_at: 1,
        };

        write_json_atomic(&target, &entry).expect("initial atomic write");
        let raw = std::fs::read_to_string(&target).expect("read written cache");
        assert!(raw.contains("hello"), "cached json missing markdown");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&target)
                .expect("stat cache file")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "cache file must be 0600");
        }

        // Overwriting an existing cache file succeeds cleanly.
        let updated = CachedPage {
            url: "https://example.com".into(),
            raw_bytes: 7,
            markdown: "updated".into(),
            etag: Some("v2".into()),
            fetched_at: 2,
        };
        write_json_atomic(&target, &updated).expect("overwrite atomic write");
        assert!(std::fs::read_to_string(&target)
            .expect("read overwritten cache")
            .contains("updated"));

        // Pre-existing exclusive temp path must fail with AlreadyExists without being unlinked.
        let existing_tmp = dir.join(".entry.json.preexisting.tmp");
        std::fs::write(&existing_tmp, "unowned").expect("seed unowned temp");
        let err = create_exclusive_temp(&dir, ".entry.json.preexisting.tmp")
            .expect_err("create_exclusive_temp must refuse existing file");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read_to_string(&existing_tmp).expect("read unowned temp"),
            "unowned",
            "unowned file must not be removed on AlreadyExists"
        );
        std::fs::remove_file(&existing_tmp).expect("cleanup seeded temp");

        // Writing over an existing directory fails on rename without leaving stray .tmp files.
        let dir_target = dir.join("blocked");
        std::fs::create_dir(&dir_target).expect("create blocked dir");
        std::fs::write(dir_target.join("keep"), "ok").expect("write sentinel");
        assert!(write_json_atomic(&dir_target, &entry).is_err());
        assert_eq!(
            std::fs::read_to_string(dir_target.join("keep")).expect("read sentinel"),
            "ok"
        );

        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("read cache dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
