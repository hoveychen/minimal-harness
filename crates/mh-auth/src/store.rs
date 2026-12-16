//! Unified file-backed credential storage and cross-process file lock.
//!
//! Layout under `<dir>` (default `~/.config/minimal-harness/<provider>/`, dir mode 0700):
//! * `accounts/<id>.json` — one account record (file mode 0600, atomic rename write).
//! * `active` — selected account `id`.
//! * `accounts/<id>.lock` — exclusive cross-process lock serializing refreshes.

use crate::crypto::{b64url, os_random};
use crate::error::{Error, Result};
use mh_core::json::Json;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Provider {
    Claude,
    Codex,
    Agy,
}

impl Provider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
            Provider::Agy => "agy",
        }
    }

    pub fn parse(s: &str) -> Option<Provider> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" => Some(Provider::Claude),
            "codex" => Some(Provider::Codex),
            "agy" => Some(Provider::Agy),
            _ => None,
        }
    }

    /// Provider-specific directory override environment variable.
    pub fn env_override(&self) -> &'static str {
        match self {
            Provider::Claude => "MH_AUTH_CLAUDE_HOME",
            Provider::Codex => "MH_AUTH_CODEX_HOME",
            Provider::Agy => "MH_AUTH_AGY_HOME",
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountStatus {
    Active,
    NeedsReauth,
}

impl AccountStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            AccountStatus::Active => "active",
            AccountStatus::NeedsReauth => "needs_reauth",
        }
    }

    pub fn parse(s: &str) -> Option<AccountStatus> {
        match s {
            "active" => Some(AccountStatus::Active),
            "needs_reauth" => Some(AccountStatus::NeedsReauth),
            _ => None,
        }
    }
}

impl fmt::Display for AccountStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Unified persisted subscription account record.
///
/// Both `expires_at` and `saved_at` are stored in **Unix seconds** (`0` = unknown).
#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub id: String,
    pub provider: Provider,
    pub email: Option<String>,
    pub name: Option<String>,
    /// Provider-specific account/workspace identifier (e.g. OpenAI `chatgpt_account_id`, Claude `account.uuid`).
    pub account_id: Option<String>,
    pub plan: Option<String>,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    /// Access token expiration timestamp in Unix seconds (`0` when unknown).
    pub expires_at: u64,
    pub scopes: Vec<String>,
    pub status: AccountStatus,
    /// Timestamp when this record was last saved, in Unix seconds.
    pub saved_at: u64,
}

impl Account {
    pub fn is_active(&self) -> bool {
        self.status == AccountStatus::Active && !self.access_token.is_empty()
    }

    /// True when the access token is expired or within `margin_secs` of expiry.
    /// If `expires_at == 0` (unknown expiry), returns `true` only when `access_token` is empty.
    pub fn needs_refresh(&self, now: u64, margin_secs: u64) -> bool {
        if self.access_token.is_empty() {
            return true;
        }
        if self.expires_at == 0 {
            return false;
        }
        now.saturating_add(margin_secs) >= self.expires_at
    }

    pub fn label(&self) -> String {
        match (&self.email, &self.plan) {
            (Some(e), Some(p)) if !p.is_empty() => format!("{} ({})", e, p),
            (Some(e), _) => e.clone(),
            (None, Some(p)) if !p.is_empty() => format!("{} ({})", self.id, p),
            _ => self.id.clone(),
        }
    }

    pub fn to_json(&self) -> Json {
        let opt = |v: &Option<String>| v.as_ref().map_or(Json::Null, |s| Json::Str(s.clone()));
        Json::obj()
            .with("id", self.id.as_str())
            .with("provider", self.provider.as_str())
            .with("email", opt(&self.email))
            .with("name", opt(&self.name))
            .with("account_id", opt(&self.account_id))
            .with("plan", opt(&self.plan))
            .with("access_token", self.access_token.as_str())
            .with("refresh_token", opt(&self.refresh_token))
            .with("id_token", opt(&self.id_token))
            .with("expires_at", self.expires_at)
            .with("scopes", Json::Arr(self.scopes.iter().map(|s| Json::Str(s.clone())).collect()))
            .with("status", self.status.as_str())
            .with("saved_at", self.saved_at)
    }

    pub fn from_json(j: &Json) -> Result<Account> {
        let s = |k: &str| j.str(k).filter(|v| !v.is_empty()).map(String::from);
        let id = s("id").ok_or_else(|| Error::new("corrupt_account", "missing id"))?;
        let provider_str = s("provider").ok_or_else(|| Error::new("corrupt_account", "missing provider"))?;
        let provider = Provider::parse(&provider_str)
            .ok_or_else(|| Error::new("corrupt_account", format!("unknown provider {:?}", provider_str)))?;
        let status = j
            .str("status")
            .and_then(AccountStatus::parse)
            .unwrap_or(AccountStatus::Active);
        let saved_at = j
            .num("saved_at")
            .map(|n| n as u64)
            .or_else(|| j.str("saved_at").and_then(parse_rfc3339))
            .unwrap_or(0);
        let expires_at = j
            .num("expires_at")
            .map(|n| n as u64)
            .or_else(|| j.str("expires_at").and_then(parse_rfc3339))
            .unwrap_or(0);
        Ok(Account {
            id,
            provider,
            email: s("email"),
            name: s("name"),
            account_id: s("account_id"),
            plan: s("plan"),
            access_token: j.str("access_token").unwrap_or("").to_string(),
            refresh_token: s("refresh_token"),
            id_token: s("id_token"),
            expires_at,
            scopes: j
                .get("scopes")
                .and_then(|a| a.as_arr())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default(),
            status,
            saved_at,
        })
    }
}

/// Validate that an account id is safe to use as a filename under `accounts/`.
pub fn valid_account_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && !id.starts_with('.')
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'@'))
}

/// Turn an arbitrary identifier (email, uuid, sub) into a filename-safe account id.
pub fn sanitize_account_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(200));
    for b in raw.trim().bytes() {
        if out.len() >= 200 {
            break;
        }
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'@') {
            out.push(b as char);
        } else {
            out.push('_');
        }
    }
    while out.starts_with('.') {
        out.remove(0);
    }
    while out.contains("..") {
        out = out.replace("..", "_");
    }
    if out.is_empty() {
        "default".into()
    } else {
        out
    }
}

#[derive(Clone, Debug)]
pub struct Store {
    pub dir: PathBuf,
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>) -> Store {
        Store { dir: dir.into() }
    }

    /// Resolve the default storage directory for `provider`:
    /// 1. Provider-specific env var (`MH_AUTH_CLAUDE_HOME` / `MH_AUTH_CODEX_HOME` / `MH_AUTH_AGY_HOME`)
    /// 2. `MH_AUTH_HOME/<provider>`
    /// 3. `$XDG_CONFIG_HOME/minimal-harness/<provider>` or `~/.config/minimal-harness/<provider>`
    ///    (Windows: `%APPDATA%\minimal-harness\<provider>`).
    pub fn default_dir(provider: Provider) -> Option<PathBuf> {
        let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        if let Some(d) = env(provider.env_override()) {
            return Some(d);
        }
        if let Some(root) = env("MH_AUTH_HOME") {
            return Some(root.join(provider.as_str()));
        }
        let base = if cfg!(windows) {
            env("APPDATA")?
        } else {
            env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config")))?
        };
        Some(base.join("minimal-harness").join(provider.as_str()))
    }

    pub fn for_provider(provider: Provider) -> Result<Store> {
        let dir = Store::default_dir(provider).ok_or_else(|| {
            Error::new(
                "storage_error",
                format!("cannot determine config directory (set MH_AUTH_HOME or {})", provider.env_override()),
            )
        })?;
        Ok(Store::new(dir))
    }

    pub fn accounts_dir(&self) -> PathBuf {
        self.dir.join("accounts")
    }

    fn ensure_dirs(&self) -> Result<()> {
        for d in [&self.dir, &self.accounts_dir()] {
            fs::create_dir_all(d).map_err(|e| io_err(d, e))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(d, fs::Permissions::from_mode(0o700));
            }
        }
        Ok(())
    }

    pub fn account_path(&self, id: &str) -> Result<PathBuf> {
        if !valid_account_id(id) {
            return Err(Error::new("invalid_account_id", format!("invalid account id {:?}", id)));
        }
        Ok(self.accounts_dir().join(format!("{}.json", id)))
    }

    pub fn load(&self, id: &str) -> Result<Option<Account>> {
        let p = self.account_path(id)?;
        match fs::read_to_string(&p) {
            Ok(t) => {
                let j = Json::parse(&t).map_err(|e| Error::new("corrupt_account", format!("{}: {}", p.display(), e)))?;
                Account::from_json(&j).map(Some)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_err(&p, e)),
        }
    }

    pub fn save(&self, account: &Account) -> Result<()> {
        self.ensure_dirs()?;
        let p = self.account_path(&account.id)?;
        write_atomic(&p, &account.to_json().to_string())
    }

    pub fn delete(&self, id: &str) -> Result<bool> {
        let p = self.account_path(id)?;
        let removed = match fs::remove_file(&p) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(io_err(&p, e)),
        };
        if self.active().as_deref() == Some(id) {
            let _ = self.clear_active();
        }
        Ok(removed)
    }

    pub fn list(&self) -> Result<Vec<Account>> {
        let mut out = Vec::new();
        let rd = match fs::read_dir(self.accounts_dir()) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(io_err(&self.accounts_dir(), e)),
        };
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if let Some(id) = name.strip_suffix(".json") {
                if let Ok(Some(a)) = self.load(id) {
                    out.push(a);
                }
            }
        }
        out.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    pub fn active(&self) -> Option<String> {
        fs::read_to_string(self.dir.join("active"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| valid_account_id(s))
    }

    pub fn set_active(&self, id: &str) -> Result<()> {
        if !valid_account_id(id) {
            return Err(Error::new("invalid_account_id", format!("invalid account id {:?}", id)));
        }
        self.ensure_dirs()?;
        write_atomic(&self.dir.join("active"), id)
    }

    pub fn clear_active(&self) -> Result<()> {
        let p = self.dir.join("active");
        match fs::remove_file(&p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_err(&p, e)),
        }
    }

    /// Resolve an account by explicit selector (`id`, `email`, or `account_id`) or the `active` file.
    pub fn resolve(&self, selector: Option<&str>) -> Result<Account> {
        match selector {
            Some(sel) => {
                if valid_account_id(sel) {
                    if let Some(a) = self.load(sel)? {
                        return Ok(a);
                    }
                }
                let all = self.list()?;
                let sel_lower = sel.to_ascii_lowercase();
                let mut matches: Vec<Account> = all
                    .into_iter()
                    .filter(|a| {
                        a.id == sel
                            || a.email.as_deref().map_or(false, |e| e.to_ascii_lowercase() == sel_lower)
                            || a.account_id.as_deref() == Some(sel)
                    })
                    .collect();
                match matches.len() {
                    1 => Ok(matches.remove(0)),
                    0 => Err(Error::new("unknown_account", format!("no saved account matching {:?}", sel))),
                    _ => Err(Error::new("ambiguous_account", format!("multiple accounts match {:?}; specify account id", sel))),
                }
            }
            None => {
                let id = self
                    .active()
                    .ok_or_else(|| Error::new("not_signed_in", "no active account; run login first"))?;
                self.load(&id)?
                    .ok_or_else(|| Error::new("unknown_account", format!("active account {:?} not found", id)))
            }
        }
    }

    /// Exclusive cross-process file lock for refreshing one account (`accounts/<id>.lock`).
    pub fn lock(&self, id: &str) -> Result<LockGuard> {
        self.ensure_dirs()?;
        self.account_path(id)?;
        let p = self.accounts_dir().join(format!("{}.lock", id));
        let start = SystemTime::now();
        loop {
            match fs::OpenOptions::new().write(true).create_new(true).open(&p) {
                Ok(_) => return Ok(LockGuard(p)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let stale = fs::metadata(&p)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|m| m.elapsed().ok())
                        .map_or(false, |a| a > Duration::from_secs(120));
                    if stale {
                        let _ = fs::remove_file(&p);
                        continue;
                    }
                    if start.elapsed().map_or(true, |e| e > Duration::from_secs(60)) {
                        return Err(Error::new("storage_error", format!("timed out waiting for {}", p.display())));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(io_err(&p, e)),
            }
        }
    }
}

pub struct LockGuard(PathBuf);

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn io_err(p: &Path, e: std::io::Error) -> Error {
    Error::new("storage_error", format!("{}: {}", p.display(), e))
}

/// Write via a 0600 temp file in the same directory + `sync_all` + atomic `rename`.
pub fn write_atomic(p: &Path, data: &str) -> Result<()> {
    let mut rnd = [0u8; 6];
    let _ = os_random(&mut rnd);
    let tmp = p.with_extension(format!("tmp{}", b64url(&rnd)));
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let res = (|| {
        let mut f = o.open(&tmp)?;
        f.write_all(data.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, p)
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(io_err(p, e));
    }
    Ok(())
}

// ---------------------------------------------------------------- RFC 3339 (UTC, seconds)

pub fn rfc3339(t: u64) -> String {
    let (days, rem) = ((t / 86400) as i64, t % 86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, rem / 3600, rem / 60 % 60, rem % 60)
}

pub fn parse_rfc3339(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (hh, mm, ss) = (n(11..13)?, n(14..16)?, n(17..19)?);
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    u64::try_from(days * 86400 + hh * 3600 + mm * 60 + ss).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mh-auth-{}-{}", tag, crate::crypto::random_token().unwrap()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn account_store_roundtrip_perms_and_lock() {
        let st = Store::new(tmpdir("store"));
        let a = Account {
            id: "user@example.com".into(),
            provider: Provider::Claude,
            email: Some("user@example.com".into()),
            name: Some("Test User".into()),
            account_id: Some("uuid-123".into()),
            plan: Some("Claude Max 5x".into()),
            access_token: "sk-ant-oat01-xxx".into(),
            refresh_token: Some("sk-ant-ort01-yyy".into()),
            id_token: None,
            expires_at: 1800003600,
            scopes: vec!["user:profile".into(), "user:inference".into()],
            status: AccountStatus::Active,
            saved_at: 1800000000,
        };
        st.save(&a).unwrap();
        assert_eq!(st.load("user@example.com").unwrap().unwrap(), a);
        st.set_active(&a.id).unwrap();
        assert_eq!(st.active().as_deref(), Some("user@example.com"));
        assert_eq!(st.resolve(None).unwrap(), a);
        assert_eq!(st.resolve(Some("USER@EXAMPLE.COM")).unwrap(), a);
        assert_eq!(st.resolve(Some("uuid-123")).unwrap(), a);
        assert_eq!(st.list().unwrap().len(), 1);
        assert!(st.load("../evil").is_err());
        assert!(st.load(".hidden").is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: PathBuf| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(st.dir.join("accounts/user@example.com.json")), 0o600);
            assert_eq!(mode(st.dir.join("active")), 0o600);
            assert_eq!(mode(st.dir.join("accounts")), 0o700);
        }

        let g = st.lock(&a.id).unwrap();
        assert!(st.dir.join("accounts/user@example.com.lock").exists());
        drop(g);
        assert!(!st.dir.join("accounts/user@example.com.lock").exists());

        assert!(st.delete(&a.id).unwrap());
        assert!(st.active().is_none());
        assert!(st.load(&a.id).unwrap().is_none());
        fs::remove_dir_all(&st.dir).unwrap();
    }
}
