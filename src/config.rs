use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{Error, Result};

pub const DEFAULT_CREDS_PATH: &str = "~/.config/k0mail/credentials.yml";
pub const DEFAULT_IMAP_HOST: &str = "imap.zoho.com";
pub const DEFAULT_IMAP_PORT: u16 = 993;
pub const DEFAULT_SMTP_HOST: &str = "smtp.zoho.com";
pub const DEFAULT_SMTP_PORT: u16 = 465;
pub const DEFAULT_TIMEOUT_SECS: f64 = 30.0;

#[derive(Clone)]
pub struct Config {
    user: String,
    password: String,
    from: Option<String>,
    imap_host: String,
    imap_port: u16,
    smtp_host: String,
    smtp_port: u16,
    timeout: Duration,
}

impl Config {
    pub fn user(&self) -> &str {
        &self.user
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    pub fn from(&self) -> Option<&str> {
        self.from.as_deref()
    }

    pub fn imap_host(&self) -> &str {
        &self.imap_host
    }

    pub fn imap_port(&self) -> u16 {
        self.imap_port
    }

    pub fn smtp_host(&self) -> &str {
        &self.smtp_host
    }

    pub fn smtp_port(&self) -> u16 {
        self.smtp_port
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("user", &self.user)
            .field("from", &self.from)
            .field("imap_host", &self.imap_host)
            .field("imap_port", &self.imap_port)
            .field("smtp_host", &self.smtp_host)
            .field("smtp_port", &self.smtp_port)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

pub fn parse_simple_yaml(text: &str) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, raw_value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        values.insert(key.to_string(), unquote(raw_value.trim()));
    }
    values
}

fn unquote(value: &str) -> String {
    let bytes = value.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if first == last && (first == b'"' || first == b'\'') {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

pub fn load_config(
    creds_path: Option<&str>,
    env: &BTreeMap<String, String>,
    timeout: Option<f64>,
) -> Result<Config> {
    let selected = select_creds_path(creds_path, env)?;
    let (values, file_missing) = read_creds(&selected)?;
    let env_user = env.get("K0MAIL_USER").map(|v| v.trim().to_string());
    let env_pass = env
        .get("K0MAIL_PASS")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());

    if file_missing
        && !(env_user.as_deref().is_some_and(|u| !u.is_empty())
            && env_pass.is_some())
    {
        return Err(Error::Config(format!(
            "credentials file not found: {} (set K0MAIL_USER and K0MAIL_PASS to override)",
            selected.display()
        )));
    }

    let user = env_user.unwrap_or_else(|| {
        values
            .get("user")
            .map_or_else(String::new, |v| v.trim().to_string())
    });
    let password = env_pass.unwrap_or_else(|| {
        values
            .get("pass")
            .map_or_else(String::new, |v| v.trim().to_string())
    });
    if user.is_empty() {
        return Err(Error::Config(format!(
            "missing 'user' in {} (or K0MAIL_USER)",
            selected.display()
        )));
    }
    if password.is_empty() {
        return Err(Error::Config(format!(
            "missing 'pass' in {} (or K0MAIL_PASS)",
            selected.display()
        )));
    }

    let from = env_or_file(env, "K0MAIL_FROM", &values, "from")
        .filter(|v| !v.is_empty());
    let imap_host = env_or_file(env, "K0MAIL_IMAP_HOST", &values, "imap_host")
        .unwrap_or_else(|| DEFAULT_IMAP_HOST.to_string());
    let smtp_host = env_or_file(env, "K0MAIL_SMTP_HOST", &values, "smtp_host")
        .unwrap_or_else(|| DEFAULT_SMTP_HOST.to_string());
    let imap_port = parse_port(
        env_or_file(env, "K0MAIL_IMAP_PORT", &values, "imap_port"),
        "IMAP port",
        DEFAULT_IMAP_PORT,
    )?;
    let smtp_port = parse_port(
        env_or_file(env, "K0MAIL_SMTP_PORT", &values, "smtp_port"),
        "SMTP port",
        DEFAULT_SMTP_PORT,
    )?;
    let timeout_value = match timeout {
        Some(seconds) => Some(seconds.to_string()),
        None => env_or_file(env, "K0MAIL_TIMEOUT", &values, "timeout"),
    };
    let effective_timeout = parse_timeout(timeout_value)?;

    Ok(Config {
        user,
        password,
        from,
        imap_host,
        imap_port,
        smtp_host,
        smtp_port,
        timeout: effective_timeout,
    })
}

fn select_creds_path(
    creds_path: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<PathBuf> {
    let raw = match creds_path {
        Some(path) => path.to_string(),
        None => env
            .get("K0MAIL_CREDS_FILE")
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| DEFAULT_CREDS_PATH.to_string()),
    };
    expand_tilde(&raw, env)
}

fn expand_tilde(
    value: &str,
    env: &BTreeMap<String, String>,
) -> Result<PathBuf> {
    let home = env
        .get("HOME")
        .cloned()
        .or_else(|| std::env::var("HOME").ok());
    if value == "~" {
        return home.map(PathBuf::from).ok_or_else(|| {
            Error::Config(
                "cannot determine home directory for credentials path"
                    .to_string(),
            )
        });
    }
    if let Some(rest) = value.strip_prefix("~/") {
        let home = home.ok_or_else(|| {
            Error::Config(
                "cannot determine home directory for credentials path"
                    .to_string(),
            )
        })?;
        return Ok(PathBuf::from(home).join(rest));
    }
    Ok(PathBuf::from(value))
}

fn read_creds(path: &Path) -> Result<(BTreeMap<String, String>, bool)> {
    match fs::read_to_string(path) {
        Ok(text) => Ok((parse_simple_yaml(&text), false)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Ok((BTreeMap::new(), true))
        }
        Err(err) => Err(Error::Config(format!(
            "cannot read credentials file {}: {err}",
            path.display()
        ))),
    }
}

fn env_or_file(
    env: &BTreeMap<String, String>,
    env_key: &str,
    values: &BTreeMap<String, String>,
    file_key: &str,
) -> Option<String> {
    let env_value = env
        .get(env_key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    env_value.or_else(|| {
        values
            .get(file_key)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

fn parse_port(value: Option<String>, name: &str, default: u16) -> Result<u16> {
    let Some(text) = value.filter(|v| !v.is_empty()) else {
        return Ok(default);
    };
    let port: i64 = text.parse().map_err(|_| {
        Error::Config(format!("{name} must be an integer, got {text:?}"))
    })?;
    if !(1..=65535).contains(&port) {
        return Err(Error::Config(format!(
            "{name} must be between 1 and 65535, got {port}"
        )));
    }
    u16::try_from(port).map_err(|_| {
        Error::Config(format!("{name} must be between 1 and 65535, got {port}"))
    })
}

fn parse_timeout(value: Option<String>) -> Result<Duration> {
    let Some(text) = value.filter(|v| !v.is_empty()) else {
        return duration_from_secs(DEFAULT_TIMEOUT_SECS);
    };
    let seconds: f64 = text.parse().map_err(|_| {
        Error::Config(format!("timeout must be a number, got {text:?}"))
    })?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return Err(Error::Config(format!(
            "timeout must be positive, got {seconds}"
        )));
    }
    duration_from_secs(seconds)
}

fn duration_from_secs(seconds: f64) -> Result<Duration> {
    Duration::try_from_secs_f64(seconds).map_err(|_| {
        Error::Config(format!("timeout is out of range, got {seconds}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn default_creds_path_uses_config_dir() {
        let path =
            select_creds_path(None, &env(&[("HOME", "/home/tester")])).unwrap();
        assert_eq!(
            path,
            PathBuf::from("/home/tester/.config/k0mail/credentials.yml")
        );
    }

    #[test]
    fn creds_file_env_override_wins() {
        let path = select_creds_path(
            None,
            &env(&[
                ("HOME", "/home/tester"),
                ("K0MAIL_CREDS_FILE", "/tmp/custom-creds.yml"),
            ]),
        )
        .unwrap();
        assert_eq!(path, PathBuf::from("/tmp/custom-creds.yml"));
    }

    #[test]
    fn parse_simple_yaml_keeps_hash_in_password() {
        let values = parse_simple_yaml(
            "# comment\nuser: user@example.com\npass: abc#def==\n",
        );
        assert_eq!(values["user"], "user@example.com");
        assert_eq!(values["pass"], "abc#def==");
    }

    #[test]
    fn parse_simple_yaml_strips_quotes() {
        let values = parse_simple_yaml("user: \"a@b.c\"\npass: 'x y'\n");
        assert_eq!(values["user"], "a@b.c");
        assert_eq!(values["pass"], "x y");
    }

    #[test]
    fn load_config_from_file() {
        let dir = std::env::temp_dir()
            .join(format!("k0mail-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("creds.yml");
        fs::write(&path, "user: user@example.com\npass: secret\n").unwrap();
        let config =
            load_config(Some(path.to_str().unwrap()), &env(&[]), None).unwrap();
        assert_eq!(config.user(), "user@example.com");
        assert_eq!(config.password(), "secret");
        assert_eq!(config.imap_host(), DEFAULT_IMAP_HOST);
        assert_eq!(config.imap_port(), DEFAULT_IMAP_PORT);
        assert_eq!(config.smtp_port(), DEFAULT_SMTP_PORT);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn password_not_in_debug() {
        let config = Config {
            user: "u@example.com".to_string(),
            password: "super-secret".to_string(),
            from: None,
            imap_host: DEFAULT_IMAP_HOST.to_string(),
            imap_port: DEFAULT_IMAP_PORT,
            smtp_host: DEFAULT_SMTP_HOST.to_string(),
            smtp_port: DEFAULT_SMTP_PORT,
            timeout: Duration::from_secs(30),
        };
        let debug = format!("{config:?}");
        assert!(!debug.contains("super-secret"));
        assert!(debug.contains("u@example.com"));
    }

    #[test]
    fn env_overrides() {
        let dir = std::env::temp_dir()
            .join(format!("k0mail-test-env-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("creds.yml");
        fs::write(&path, "user: old@example.com\npass: oldpass\n").unwrap();
        let config = load_config(
            Some(path.to_str().unwrap()),
            &env(&[
                ("K0MAIL_USER", "new@example.com"),
                ("K0MAIL_PASS", "newpass"),
                ("K0MAIL_IMAP_PORT", "143"),
                ("K0MAIL_IMAP_HOST", "imap.example.com"),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(config.user(), "new@example.com");
        assert_eq!(config.password(), "newpass");
        assert_eq!(config.imap_port(), 143);
        assert_eq!(config.imap_host(), "imap.example.com");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_only_without_file() {
        let config = load_config(
            Some("/nonexistent/k0mail-creds.yml"),
            &env(&[("K0MAIL_USER", "u@example.com"), ("K0MAIL_PASS", "p")]),
            None,
        )
        .unwrap();
        assert_eq!(config.user(), "u@example.com");
        assert_eq!(config.password(), "p");
    }

    #[test]
    fn missing_credentials_raises() {
        let result =
            load_config(Some("/nonexistent/k0mail-creds.yml"), &env(&[]), None);
        assert!(result.is_err());
    }

    #[test]
    fn bad_port_raises() {
        let result = load_config(
            Some("/nonexistent/k0mail-creds.yml"),
            &env(&[("K0MAIL_IMAP_PORT", "99999")]),
            None,
        );
        assert!(result.is_err());
    }
}
