use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

const TEMPLATE: &str = "# rcal configuration\n\
# [caldav]\n\
# url = \"https://example.com/caldav/calendar/\"\n\
# username = \"user\"\n\
# password = \"secret\"\n\
# password_cmd = \"pass show caldav\"\n\
# verify_tls = true\n";

#[derive(Debug, Clone, Deserialize)]
struct RawConfig {
    #[serde(default)]
    caldav: Option<RawCaldav>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawCaldav {
    url: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    password_cmd: Option<String>,
    #[serde(default = "default_verify_tls")]
    verify_tls: bool,
}

fn default_verify_tls() -> bool {
    true
}

#[derive(Clone)]
pub struct CaldavConfig {
    pub url: String,
    pub username: String,
    pub password: Option<String>,
    pub password_cmd: Option<String>,
    pub verify_tls: bool,
}

impl fmt::Debug for CaldavConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaldavConfig")
            .field("url", &self.url)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field(
                "password_cmd",
                &self.password_cmd.as_ref().map(|_| "<redacted>"),
            )
            .field("verify_tls", &self.verify_tls)
            .finish()
    }
}

impl CaldavConfig {
    pub fn password(&self) -> Result<String> {
        if let Some(cmd) = self
            .password_cmd
            .as_deref()
            .filter(|c| !c.trim().is_empty())
        {
            let output = Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .output()
                .with_context(|| "could not run password_cmd")?;
            if !output.status.success() {
                bail!("password_cmd failed with status {}", output.status);
            }
            let text =
                String::from_utf8(output.stdout).context("password_cmd output is not UTF-8")?;
            let first = text.lines().next().unwrap_or("").trim_end_matches('\r');
            if first.is_empty() {
                bail!("password_cmd returned an empty password");
            }
            return Ok(first.to_string());
        }
        if let Some(password) = &self.password {
            return Ok(password.clone());
        }
        Ok(String::new())
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub caldav: Option<CaldavConfig>,
}

pub fn default_config_path() -> Result<PathBuf> {
    let dir = dirs::config_dir().context("could not determine the user config directory")?;
    Ok(dir.join("rcal").join("config.toml"))
}

fn ensure_private(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("could not set permissions on {}", path.display()))?;
    }
    Ok(())
}

pub fn create_template(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create config directory {}", parent.display()))?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("could not create {}", path.display()))?;
    file.write_all(TEMPLATE.as_bytes())?;
    file.sync_all()?;
    ensure_private(path)?;
    Ok(())
}

pub fn load_from(path: &Path) -> Result<Config> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            create_template(path)?;
            bail!(
                "configuration file created at {}; fill in [caldav] settings",
                path.display()
            );
        }
        Err(err) => {
            return Err(err).with_context(|| format!("could not read {}", path.display()));
        }
    };
    ensure_private(path)?;
    let raw: RawConfig =
        toml::from_str(&text).with_context(|| format!("could not parse {}", path.display()))?;
    let caldav = raw
        .caldav
        .map(|c| {
            if c.url.trim().is_empty() {
                bail!("[caldav] url must not be empty");
            }
            Ok(CaldavConfig {
                url: c.url,
                username: c.username,
                password: c.password,
                password_cmd: c.password_cmd,
                verify_tls: c.verify_tls,
            })
        })
        .transpose()?;
    Ok(Config { caldav })
}

pub fn load_default() -> Result<Config> {
    load_from(&default_config_path()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rcal-config-test-{}-{}-{}",
            name,
            std::process::id(),
            TEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    #[test]
    fn missing_config_creates_commented_template_with_0600() {
        let path = temp_path("template");
        let err = load_from(&path).unwrap_err();
        assert!(err.to_string().contains("configuration file created"));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# [caldav]"));
        assert!(text.contains("# verify_tls = true"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn parses_config_and_resolves_password_cmd_first_line() {
        let path = temp_path("parse");
        fs::write(
            &path,
            "[caldav]\nurl = \"http://localhost:8080/cal/\"\nusername = \"u\"\npassword = \"ignored\"\npassword_cmd = \"printf 's3cr3t\\\\nsecond\\\\n'\"\nverify_tls = false\n",
        )
        .unwrap();
        let cfg = load_from(&path).unwrap().caldav.unwrap();
        assert_eq!(cfg.url, "http://localhost:8080/cal/");
        assert_eq!(cfg.username, "u");
        assert!(!cfg.verify_tls);
        assert_eq!(cfg.password().unwrap(), "s3cr3t");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn plain_password_and_missing_caldav_section() {
        let path = temp_path("password");
        fs::write(
            &path,
            "[caldav]\nurl = \"https://example.org/dav/\"\nusername = \"u\"\npassword = \"pw\"\n",
        )
        .unwrap();
        let cfg = load_from(&path).unwrap().caldav.unwrap();
        assert!(cfg.verify_tls);
        assert_eq!(cfg.password().unwrap(), "pw");
        fs::write(&path, "").unwrap();
        assert!(load_from(&path).unwrap().caldav.is_none());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn caldav_config_debug_redacts_secrets() {
        let cfg = CaldavConfig {
            url: "https://example.org/dav/".into(),
            username: "u".into(),
            password: Some("s3cr3t".into()),
            password_cmd: Some("pass show caldav".into()),
            verify_tls: true,
        };
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("s3cr3t"));
        assert!(!debug.contains("pass show caldav"));
        assert!(debug.contains("<redacted>"));
    }
}
