use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

fn default_onvif_port() -> u16 {
    80
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Camera {
    pub name: String,
    pub ip: String,
    /// ONVIF/device HTTP port.
    #[serde(default = "default_onvif_port")]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    /// ONVIF media profile token; None = auto-pick main stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_token: Option<String>,
    /// Explicit RTSP URL override; skips ONVIF stream resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtsp_url: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Config {
    #[serde(default)]
    pub cameras: Vec<Camera>,
    #[serde(default)]
    pub selected: Option<usize>,
}

impl Config {
    pub fn path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("camon")
            .join("config.json")
    }

    /// Returns (config, error message) — a missing file is not an error.
    pub fn load() -> (Config, Option<String>) {
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(s) => match serde_json::from_str::<Config>(&s) {
                Ok(c) => (c, None),
                Err(e) => (Config::default(), Some(format!("{}: {e}", path.display()))),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => (Config::default(), None),
            Err(e) => (Config::default(), Some(format!("{}: {e}", path.display()))),
        }
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_at(&Self::path())
    }

    pub fn save_at(&self, path: &std::path::Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, json).map_err(|e| format!("{}: {e}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}
