use anyhow::{Context, Result, bail, ensure};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

const SERVICE: &str = "app.mousa";
const META_KEY: &str = "ytdlp-auth-meta";
const COOKIE_CHUNK_PREFIX: &str = "ytdlp-auth-cookies-";
// Windows Credential Manager limits each credential blob to 2560 bytes of UTF-16LE
// (1280 code units). Keeping chunks at 900 chars stays safely under that limit.
const CHUNK_CHARS: usize = 900;
const NETSCAPE_HEADER: &str = "# Netscape HTTP Cookie File";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    None,
    Cookies,
    CookiesFromBrowser,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthStatus {
    pub configured: bool,
    pub mode: AuthMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cookie_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
}

impl AuthStatus {
    fn none() -> Self {
        Self {
            configured: false,
            mode: AuthMode::None,
            cookie_count: None,
            browser: None,
            updated_at: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredMeta {
    mode: AuthMode,
    #[serde(default)]
    chunks: usize,
    #[serde(default)]
    cookie_count: Option<usize>,
    #[serde(default)]
    browser: Option<String>,
    updated_at: i64,
}

trait SecretStore {
    fn set(&self, name: &str, value: &str) -> Result<()>;
    fn get(&self, name: &str) -> Result<Option<String>>;
    fn delete(&self, name: &str) -> Result<()>;
}

struct KeyringStore;

impl SecretStore for KeyringStore {
    fn set(&self, name: &str, value: &str) -> Result<()> {
        keyring::Entry::new(SERVICE, name)?.set_password(value)?;
        Ok(())
    }

    fn get(&self, name: &str) -> Result<Option<String>> {
        match keyring::Entry::new(SERVICE, name)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn delete(&self, name: &str) -> Result<()> {
        match keyring::Entry::new(SERVICE, name)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

struct TempCookieFile {
    path: PathBuf,
}

impl TempCookieFile {
    fn create(contents: &str) -> Result<Self> {
        let dir = std::env::temp_dir();
        for _ in 0..16 {
            let mut random = [0u8; 16];
            rand::rng().fill_bytes(&mut random);
            let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
            let path = dir.join(format!("mousa-ytdlp-{suffix}.cookies"));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(mut file) => {
                    if let Err(error) = file
                        .write_all(contents.as_bytes())
                        .and_then(|()| file.flush())
                    {
                        drop(file);
                        let _ = fs::remove_file(&path);
                        return Err(error).context("Failed to write temporary yt-dlp cookie file");
                    }
                    return Ok(Self { path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error).context("Failed to create temporary yt-dlp cookie file");
                }
            }
        }
        bail!("Could not allocate a unique temporary yt-dlp cookie file")
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempCookieFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Holds authentication arguments (and any scoped temporary cookie file) for a
/// `yt-dlp` invocation. Dropping this guard removes any temporary cookie file.
pub struct YtdlpAuthGuard {
    args: Vec<String>,
    mpv_option: Option<String>,
    _temp_file: Option<TempCookieFile>,
}

impl YtdlpAuthGuard {
    pub fn none() -> Self {
        Self {
            args: Vec::new(),
            mpv_option: None,
            _temp_file: None,
        }
    }

    pub fn is_authenticated(&self) -> bool {
        !self.args.is_empty()
    }

    pub fn args(&self) -> &[String] {
        &self.args
    }

    pub fn apply(&self, command: &mut Command) {
        if !self.args.is_empty() {
            command.args(&self.args);
        }
    }

    /// Formats mpv's `ytdl-raw-options` property by appending the active yt-dlp
    /// authentication option (if any) to `base`.
    pub fn mpv_ytdl_raw_options(&self, base: &str) -> String {
        match &self.mpv_option {
            Some(opt) if !base.is_empty() => format!("{base},{opt}"),
            Some(opt) => opt.clone(),
            None => base.to_owned(),
        }
    }
}

fn chunk_key(index: usize) -> String {
    format!("{COOKIE_CHUNK_PREFIX}{index}")
}

fn read_meta(store: &dyn SecretStore) -> Result<Option<StoredMeta>> {
    let Some(raw) = store.get(META_KEY)? else {
        return Ok(None);
    };
    let meta: StoredMeta =
        serde_json::from_str(&raw).context("Stored yt-dlp auth metadata is invalid")?;
    Ok(Some(meta))
}

fn normalize_netscape_cookies(raw: &str) -> Result<(String, usize)> {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut cookie_count = 0usize;
    let mut has_netscape_header = false;

    for line in normalized.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("# Netscape HTTP Cookie File")
            || trimmed.starts_with("# HTTP Cookie File")
        {
            has_netscape_header = true;
            continue;
        }
        // `#HttpOnly_` is a valid Netscape cookie line prefix; other `#` lines are comments.
        if trimmed.starts_with('#') && !trimmed.starts_with("#HttpOnly_") {
            continue;
        }
        let columns: Vec<&str> = line.split('\t').collect();
        ensure!(
            columns.len() == 7,
            "Invalid Netscape cookies.txt line: expected 7 tab-separated fields, found {}",
            columns.len()
        );
        ensure!(
            !columns[0].trim().is_empty() && !columns[5].trim().is_empty(),
            "Invalid Netscape cookies.txt line: domain and cookie name must be non-empty"
        );
        cookie_count += 1;
    }

    ensure!(
        cookie_count > 0,
        "cookies.txt content does not contain any valid Netscape cookie entries"
    );

    let mut content = if has_netscape_header {
        normalized
    } else {
        format!("{NETSCAPE_HEADER}\n{normalized}")
    };
    if !content.ends_with('\n') {
        content.push('\n');
    }

    Ok((content, cookie_count))
}

fn split_chunks(content: &str) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;
    for ch in content.chars() {
        current.push(ch);
        count += 1;
        if count >= CHUNK_CHARS {
            chunks.push(std::mem::take(&mut current));
            count = 0;
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn validate_browser_spec(browser: &str) -> Result<String> {
    let trimmed = browser.trim();
    ensure!(!trimmed.is_empty(), "Browser specification cannot be empty");
    ensure!(
        !trimmed.starts_with('-'),
        "Browser specification cannot start with '-'"
    );
    ensure!(
        !trimmed.chars().any(|c| c.is_control() || c == ','),
        "Browser specification contains unsupported characters"
    );
    Ok(trimmed.to_owned())
}

fn configure_cookies_with_store(store: &dyn SecretStore, cookies_txt: &str) -> Result<AuthStatus> {
    let (content, cookie_count) = normalize_netscape_cookies(cookies_txt)?;
    let old_chunks = read_meta(store).ok().flatten().map_or(0, |m| m.chunks);
    let chunks = split_chunks(&content);

    for (index, chunk) in chunks.iter().enumerate() {
        store.set(&chunk_key(index), chunk)?;
    }

    let updated_at = crate::integrations::now();
    let meta = StoredMeta {
        mode: AuthMode::Cookies,
        chunks: chunks.len(),
        cookie_count: Some(cookie_count),
        browser: None,
        updated_at,
    };
    store.set(META_KEY, &serde_json::to_string(&meta)?)?;

    for index in chunks.len()..old_chunks {
        let _ = store.delete(&chunk_key(index));
    }

    Ok(AuthStatus {
        configured: true,
        mode: AuthMode::Cookies,
        cookie_count: Some(cookie_count),
        browser: None,
        updated_at: Some(updated_at),
    })
}

fn configure_browser_with_store(store: &dyn SecretStore, browser: &str) -> Result<AuthStatus> {
    let browser = validate_browser_spec(browser)?;
    let old_chunks = read_meta(store).ok().flatten().map_or(0, |m| m.chunks);
    let updated_at = crate::integrations::now();
    let meta = StoredMeta {
        mode: AuthMode::CookiesFromBrowser,
        chunks: 0,
        cookie_count: None,
        browser: Some(browser.clone()),
        updated_at,
    };
    store.set(META_KEY, &serde_json::to_string(&meta)?)?;

    for index in 0..old_chunks {
        let _ = store.delete(&chunk_key(index));
    }

    Ok(AuthStatus {
        configured: true,
        mode: AuthMode::CookiesFromBrowser,
        cookie_count: None,
        browser: Some(browser),
        updated_at: Some(updated_at),
    })
}

fn status_with_store(store: &dyn SecretStore) -> Result<AuthStatus> {
    let Some(meta) = read_meta(store)? else {
        return Ok(AuthStatus::none());
    };
    Ok(AuthStatus {
        configured: meta.mode != AuthMode::None,
        mode: meta.mode,
        cookie_count: meta.cookie_count,
        browser: meta.browser,
        updated_at: Some(meta.updated_at),
    })
}

fn clear_with_store(store: &dyn SecretStore) -> Result<AuthStatus> {
    let old_chunks = read_meta(store).ok().flatten().map_or(0, |m| m.chunks);
    store.delete(META_KEY)?;
    for index in 0..old_chunks {
        store.delete(&chunk_key(index))?;
    }
    Ok(AuthStatus::none())
}

fn prepare_with_store(store: &dyn SecretStore) -> Result<YtdlpAuthGuard> {
    let Some(meta) = read_meta(store)? else {
        return Ok(YtdlpAuthGuard::none());
    };
    match meta.mode {
        AuthMode::None => Ok(YtdlpAuthGuard::none()),
        AuthMode::Cookies => {
            let mut content = String::new();
            for index in 0..meta.chunks {
                let chunk = store
                    .get(&chunk_key(index))?
                    .with_context(|| format!("Missing yt-dlp cookie chunk {index}"))?;
                content.push_str(&chunk);
            }
            let temp_file = TempCookieFile::create(&content)?;
            let path_str = temp_file
                .path()
                .to_str()
                .context("Temporary cookie file path is not valid UTF-8")?
                .to_owned();
            Ok(YtdlpAuthGuard {
                args: vec!["--cookies".into(), path_str.clone()],
                mpv_option: Some(format!("cookies={path_str}")),
                _temp_file: Some(temp_file),
            })
        }
        AuthMode::CookiesFromBrowser => {
            let browser = meta
                .browser
                .context("Stored yt-dlp browser auth is missing browser specification")?;
            Ok(YtdlpAuthGuard {
                args: vec!["--cookies-from-browser".into(), browser.clone()],
                mpv_option: Some(format!("cookies-from-browser={browser}")),
                _temp_file: None,
            })
        }
    }
}

/// Store Netscape `cookies.txt` content securely in the OS keyring.
pub fn configure_cookies(cookies_txt: &str) -> Result<AuthStatus> {
    configure_cookies_with_store(&KeyringStore, cookies_txt)
}

/// Store a `yt-dlp --cookies-from-browser` specification in the OS keyring.
pub fn configure_cookies_from_browser(browser: &str) -> Result<AuthStatus> {
    configure_browser_with_store(&KeyringStore, browser)
}

/// Return current yt-dlp authentication status without exposing any credentials.
pub fn status() -> Result<AuthStatus> {
    status_with_store(&KeyringStore)
}

/// Remove stored yt-dlp authentication credentials from the OS keyring.
pub fn clear() -> Result<AuthStatus> {
    clear_with_store(&KeyringStore)
}

/// Prepare authentication arguments (and a restricted temporary cookie file when
/// using stored cookies) for a `yt-dlp` invocation.
pub fn prepare() -> Result<YtdlpAuthGuard> {
    prepare_with_store(&KeyringStore)
}

/// Best-effort variant of [`prepare`] for callers where an unavailable OS keyring
/// (such as headless environments without a secret service) should fall back to
/// unauthenticated `yt-dlp` rather than aborting.
pub fn prepare_or_none() -> YtdlpAuthGuard {
    prepare().unwrap_or_else(|_| YtdlpAuthGuard::none())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MemoryStore {
        entries: Mutex<HashMap<String, String>>,
    }

    impl SecretStore for MemoryStore {
        fn set(&self, name: &str, value: &str) -> Result<()> {
            self.entries
                .lock()
                .unwrap()
                .insert(name.to_owned(), value.to_owned());
            Ok(())
        }

        fn get(&self, name: &str) -> Result<Option<String>> {
            Ok(self.entries.lock().unwrap().get(name).cloned())
        }

        fn delete(&self, name: &str) -> Result<()> {
            self.entries.lock().unwrap().remove(name);
            Ok(())
        }
    }

    const SAMPLE_COOKIES: &str = "\
# Netscape HTTP Cookie File
.youtube.com\tTRUE\t/\tTRUE\t2147483647\tSID\tsecret-sid-value
#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t2147483647\tHSID\tsecret-hsid-value
";

    #[test]
    fn unconfigured_status_and_guard_are_empty() {
        let store = MemoryStore::default();
        let status = status_with_store(&store).unwrap();
        assert!(!status.configured);
        assert_eq!(status.mode, AuthMode::None);
        assert_eq!(status.cookie_count, None);
        assert_eq!(status.browser, None);

        let guard = prepare_with_store(&store).unwrap();
        assert!(!guard.is_authenticated());
        assert!(guard.args().is_empty());
        assert_eq!(
            guard.mpv_ytdl_raw_options("check-formats="),
            "check-formats="
        );
    }

    #[test]
    fn cookies_round_trip_status_never_leaks_secrets_and_temp_file_cleans_up() {
        let store = MemoryStore::default();
        let status = configure_cookies_with_store(&store, SAMPLE_COOKIES).unwrap();
        assert!(status.configured);
        assert_eq!(status.mode, AuthMode::Cookies);
        assert_eq!(status.cookie_count, Some(2));
        assert_eq!(status.browser, None);

        let serialized = serde_json::to_string(&status).unwrap();
        assert!(!serialized.contains("secret-sid-value"));
        assert!(!serialized.contains("secret-hsid-value"));

        let cookie_path = {
            let guard = prepare_with_store(&store).unwrap();
            assert!(guard.is_authenticated());
            assert_eq!(guard.args().len(), 2);
            assert_eq!(guard.args()[0], "--cookies");
            let path = PathBuf::from(&guard.args()[1]);
            assert!(path.is_file());
            let written = fs::read_to_string(&path).unwrap();
            assert!(written.contains("secret-sid-value"));
            assert!(written.contains("#HttpOnly_.youtube.com"));
            assert_eq!(
                guard.mpv_ytdl_raw_options("check-formats="),
                format!("check-formats=,cookies={}", path.display())
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }
            path
        };
        assert!(!cookie_path.exists());
    }

    #[test]
    fn large_cookie_files_are_chunked_and_cleaned_up_on_overwrite_and_clear() {
        let store = MemoryStore::default();
        let mut big = String::from("# Netscape HTTP Cookie File\n");
        for i in 0..40 {
            big.push_str(&format!(
                ".youtube.com\tTRUE\t/\tTRUE\t2147483647\tCOOKIE_{i}\t{}\n",
                "x".repeat(80)
            ));
        }

        let status = configure_cookies_with_store(&store, &big).unwrap();
        assert_eq!(status.cookie_count, Some(40));
        let meta = read_meta(&store).unwrap().unwrap();
        assert!(meta.chunks > 2);

        let guard = prepare_with_store(&store).unwrap();
        let written = fs::read_to_string(&guard.args()[1]).unwrap();
        assert_eq!(written, big);
        drop(guard);

        // Overwrite with a smaller cookie file and verify stale chunks are removed.
        configure_cookies_with_store(&store, SAMPLE_COOKIES).unwrap();
        let new_meta = read_meta(&store).unwrap().unwrap();
        assert_eq!(new_meta.chunks, 1);
        assert!(store.get(&chunk_key(1)).unwrap().is_none());

        // Clear removes metadata and remaining chunk.
        let cleared = clear_with_store(&store).unwrap();
        assert!(!cleared.configured);
        assert_eq!(cleared.mode, AuthMode::None);
        assert!(store.entries.lock().unwrap().is_empty());
    }

    #[test]
    fn cookies_without_header_get_netscape_header_prepended() {
        let store = MemoryStore::default();
        let raw = ".youtube.com\tTRUE\t/\tTRUE\t2147483647\tSID\tvalue123";
        let status = configure_cookies_with_store(&store, raw).unwrap();
        assert_eq!(status.cookie_count, Some(1));
        let guard = prepare_with_store(&store).unwrap();
        let written = fs::read_to_string(&guard.args()[1]).unwrap();
        assert!(written.starts_with("# Netscape HTTP Cookie File\n"));
        assert!(written.ends_with('\n'));
    }

    #[test]
    fn invalid_cookies_are_rejected() {
        let store = MemoryStore::default();
        assert!(configure_cookies_with_store(&store, "").is_err());
        assert!(configure_cookies_with_store(&store, "# only a comment\n").is_err());
        assert!(configure_cookies_with_store(&store, "not\ta\tvalid\tline").is_err());
    }

    #[test]
    fn cookies_from_browser_round_trip_and_validation() {
        let store = MemoryStore::default();
        assert!(configure_browser_with_store(&store, "").is_err());
        assert!(configure_browser_with_store(&store, "--bad").is_err());
        assert!(configure_browser_with_store(&store, "firefox,bad").is_err());

        let status = configure_browser_with_store(&store, "firefox").unwrap();
        assert!(status.configured);
        assert_eq!(status.mode, AuthMode::CookiesFromBrowser);
        assert_eq!(status.browser.as_deref(), Some("firefox"));

        let guard = prepare_with_store(&store).unwrap();
        assert_eq!(guard.args(), &["--cookies-from-browser", "firefox"]);
        assert_eq!(
            guard.mpv_ytdl_raw_options("check-formats="),
            "check-formats=,cookies-from-browser=firefox"
        );
    }
}
