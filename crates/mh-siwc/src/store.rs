//! Local credential storage ("Registration and sign-in" §5, "Accounts and sessions").
//!
//! Layout under the storage dir (default `~/.config/minimal-harness/chatgpt/`, dir 0700):
//! * `host.json` — this host's stable `ext_agent_host_id` (`urn:uuid:…`).
//! * `accounts/<issued client_id>.json` — one record per registration (file 0600, atomic writes).
//! * `active` — issued client id of the selected account.
//! * `accounts/<client_id>.lock` — serializes refreshes across processes.

use crate::crypto::random_urn_uuid;
use crate::error::{Error, Result};
use crate::json::Json;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Profile {
    pub client_id: String,
    pub ext_agent_host_id: String,
    /// `connected` | `pending` (client registered, tokens not yet obtained) | `signed_out` | `expired`.
    pub status: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub issuer: String,
    pub subject: Option<String>,
    pub id_token: Option<String>,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub token_type: Option<String>,
    pub expires_in: u64,
    pub scopes: Vec<String>,
    /// Unix seconds when the token response was received (written as RFC 3339 `saved_at`).
    pub saved_at: u64,
    /// Opaque `earliest_refresh_at` from the token response, stored as returned.
    pub earliest_refresh_at: Option<Json>,
}

pub const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";

impl Profile {
    /// ChatGPT plan usage is enabled only with credentials and the granted direct scope.
    pub fn sharing(&self) -> bool {
        self.status == "connected" && self.access_token.is_some() && self.scopes.iter().any(|s| s == PLAN_SCOPE)
    }
    pub fn expires_at(&self) -> u64 {
        self.saved_at + self.expires_in
    }
    pub fn label(&self) -> String {
        let short: String = self.client_id.chars().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect();
        format!("{} [{}]", self.email.as_deref().unwrap_or("(unknown account)"), short)
    }

    pub fn to_json(&self) -> Json {
        let opt = |v: &Option<String>| v.as_ref().map_or(Json::Null, |s| Json::Str(s.clone()));
        Json::obj()
            .with("email", opt(&self.email))
            .with("name", opt(&self.name))
            .with("issuer", self.issuer.as_str())
            .with("subject", opt(&self.subject))
            .with("client_id", self.client_id.as_str())
            .with("ext_agent_host_id", self.ext_agent_host_id.as_str())
            .with("status", self.status.as_str())
            .with("id_token", opt(&self.id_token))
            .with("access_token", opt(&self.access_token))
            .with("refresh_token", opt(&self.refresh_token))
            .with("token_type", opt(&self.token_type))
            .with("expires_in", self.expires_in)
            .with("scopes", Json::Arr(self.scopes.iter().map(|s| Json::Str(s.clone())).collect()))
            .with("saved_at", rfc3339(self.saved_at))
            .with("earliest_refresh_at", self.earliest_refresh_at.clone().unwrap_or(Json::Null))
    }

    pub fn from_json(j: &Json) -> Result<Profile> {
        let s = |k: &str| j.str(k).map(String::from);
        let client_id = s("client_id").ok_or_else(|| Error::new("corrupt_profile", "missing client_id"))?;
        Ok(Profile {
            client_id,
            ext_agent_host_id: s("ext_agent_host_id").unwrap_or_default(),
            status: s("status").unwrap_or_else(|| "connected".into()),
            email: s("email"),
            name: s("name"),
            issuer: s("issuer").unwrap_or_else(|| crate::jwt::ISSUER.into()),
            subject: s("subject"),
            id_token: s("id_token"),
            access_token: s("access_token"),
            refresh_token: s("refresh_token"),
            token_type: s("token_type"),
            expires_in: j.num("expires_in").unwrap_or(0.0) as u64,
            scopes: j
                .get("scopes")
                .and_then(|a| a.as_arr())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default(),
            saved_at: j.str("saved_at").and_then(parse_rfc3339).unwrap_or(0),
            earliest_refresh_at: j.get("earliest_refresh_at").filter(|v| **v != Json::Null).cloned(),
        })
    }
}

pub struct Store {
    pub dir: PathBuf,
}

/// Issued client ids are validated before they become file names.
pub fn valid_client_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 200 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') && id != crate::oauth::DYNAMIC_CLIENT
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>) -> Store {
        Store { dir: dir.into() }
    }

    /// `$MH_SIWC_HOME`, else `$XDG_CONFIG_HOME/minimal-harness/chatgpt`, else
    /// `~/.config/minimal-harness/chatgpt` (Windows: `%APPDATA%\minimal-harness\chatgpt`).
    pub fn default_dir() -> Option<PathBuf> {
        let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        if let Some(d) = env("MH_SIWC_HOME") {
            return Some(d);
        }
        let base = if cfg!(windows) {
            env("APPDATA")?
        } else {
            env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config")))?
        };
        Some(base.join("minimal-harness").join("chatgpt"))
    }

    fn accounts(&self) -> PathBuf {
        self.dir.join("accounts")
    }

    fn ensure_dirs(&self) -> Result<()> {
        for d in [&self.dir, &self.accounts()] {
            fs::create_dir_all(d).map_err(|e| io_err(d, e))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(d, fs::Permissions::from_mode(0o700));
            }
        }
        Ok(())
    }

    /// Stable per-host id, created on first use.
    pub fn host_id(&self) -> Result<String> {
        let p = self.dir.join("host.json");
        if let Ok(t) = fs::read_to_string(&p) {
            if let Some(id) = Json::parse(&t).ok().and_then(|j| j.str("ext_agent_host_id").map(String::from)) {
                return Ok(id);
            }
        }
        self.ensure_dirs()?;
        let id = random_urn_uuid().map_err(|e| Error::new("storage_error", e))?;
        write_atomic(&p, &Json::obj().with("ext_agent_host_id", id.as_str()).to_string())?;
        Ok(id)
    }

    fn profile_path(&self, client_id: &str) -> Result<PathBuf> {
        if !valid_client_id(client_id) {
            return Err(Error::new("registration_incomplete", format!("invalid issued client id {:?}", client_id)));
        }
        Ok(self.accounts().join(format!("{}.json", client_id)))
    }

    pub fn load(&self, client_id: &str) -> Result<Option<Profile>> {
        let p = self.profile_path(client_id)?;
        match fs::read_to_string(&p) {
            Ok(t) => {
                let j = Json::parse(&t).map_err(|e| Error::new("corrupt_profile", format!("{}: {}", p.display(), e)))?;
                Profile::from_json(&j).map(Some)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_err(&p, e)),
        }
    }

    pub fn save(&self, prof: &Profile) -> Result<()> {
        self.ensure_dirs()?;
        let p = self.profile_path(&prof.client_id)?;
        write_atomic(&p, &prof.to_json().to_string())
    }

    pub fn list(&self) -> Result<Vec<Profile>> {
        let mut out = Vec::new();
        let rd = match fs::read_dir(self.accounts()) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(io_err(&self.accounts(), e)),
        };
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if let Some(id) = name.strip_suffix(".json") {
                if let Ok(Some(p)) = self.load(id) {
                    out.push(p);
                }
            }
        }
        out.sort_unstable_by(|a, b| a.client_id.cmp(&b.client_id));
        Ok(out)
    }

    pub fn active(&self) -> Option<String> {
        fs::read_to_string(self.dir.join("active")).ok().map(|s| s.trim().to_string()).filter(|s| valid_client_id(s))
    }

    pub fn set_active(&self, client_id: &str) -> Result<()> {
        self.ensure_dirs()?;
        write_atomic(&self.dir.join("active"), client_id)
    }

    /// Exclusive cross-process lock for refreshing one registration's rotating token.
    pub fn lock(&self, client_id: &str) -> Result<LockGuard> {
        self.ensure_dirs()?;
        self.profile_path(client_id)?;
        let p = self.accounts().join(format!("{}.lock", client_id));
        let start = SystemTime::now();
        loop {
            match fs::OpenOptions::new().write(true).create_new(true).open(&p) {
                Ok(_) => return Ok(LockGuard(p)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    // A holder that died leaves the file behind; treat >120s as stale.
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
                    std::thread::sleep(Duration::from_millis(100));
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

/// Write via a 0600 temp file in the same directory + rename (atomic on POSIX and NTFS).
pub fn write_atomic(p: &Path, data: &str) -> Result<()> {
    let mut rnd = [0u8; 6];
    let _ = crate::crypto::os_random(&mut rnd);
    let tmp = p.with_extension(format!("tmp{}", crate::crypto::b64url(&rnd)));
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
    // civil_from_days (Howard Hinnant)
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

    pub fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mh-siwc-{}-{}", tag, crate::crypto::random_token().unwrap()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn time_roundtrip() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1790032532), "2026-09-21T23:15:32Z");
        for t in [0u64, 951782400, 1790032532, 4102444800] {
            assert_eq!(parse_rfc3339(&rfc3339(t)), Some(t));
        }
    }

    #[test]
    fn profile_store_roundtrip_and_perms() {
        let st = Store::new(tmpdir("store"));
        let h = st.host_id().unwrap();
        assert_eq!(st.host_id().unwrap(), h, "host id is stable");
        let p = Profile {
            client_id: "oaiapp_abc-1".into(),
            ext_agent_host_id: h.clone(),
            status: "connected".into(),
            email: Some("u@example.com".into()),
            issuer: crate::jwt::ISSUER.into(),
            subject: Some("user-1".into()),
            access_token: Some("at".into()),
            refresh_token: Some("rt".into()),
            token_type: Some("bearer".into()),
            expires_in: 3600,
            scopes: vec!["openid".into(), PLAN_SCOPE.into()],
            saved_at: 1790032532,
            earliest_refresh_at: Some(Json::Num(1790034000.0)),
            ..Default::default()
        };
        st.save(&p).unwrap();
        assert_eq!(st.load("oaiapp_abc-1").unwrap().unwrap(), p);
        assert!(p.sharing());
        st.set_active("oaiapp_abc-1").unwrap();
        assert_eq!(st.active().as_deref(), Some("oaiapp_abc-1"));
        assert_eq!(st.list().unwrap().len(), 1);
        assert!(st.load("../evil").is_err());
        assert!(st.load(crate::oauth::DYNAMIC_CLIENT).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: PathBuf| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(st.dir.join("accounts/oaiapp_abc-1.json")), 0o600);
            assert_eq!(mode(st.dir.join("host.json")), 0o600);
            assert_eq!(mode(st.dir.join("accounts")), 0o700);
        }
        let g = st.lock("oaiapp_abc-1").unwrap();
        assert!(st.dir.join("accounts/oaiapp_abc-1.lock").exists());
        drop(g);
        assert!(!st.dir.join("accounts/oaiapp_abc-1.lock").exists());
        fs::remove_dir_all(&st.dir).unwrap();
    }
}
