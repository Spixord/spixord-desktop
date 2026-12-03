use std::{collections::HashSet, env, path::PathBuf};

use anyhow::{Context, bail};

#[derive(Clone)]
pub struct RuntimeConfig {
    pub port: u16,
    pub allowed_origins: HashSet<String>,
    pub auth_url: String,
    pub tools_file: PathBuf,
}

/// Runtime environment variable, else the value baked in at build time, else the dev default.
fn setting(name: &str, built_in: Option<&str>, dev_default: &str) -> String {
    env::var(name).unwrap_or_else(|_| built_in.unwrap_or(dev_default).to_owned())
}

/// Installed builds read tools.json beside the executable, never from the working directory.
fn default_tools_file() -> PathBuf {
    let beside_exe = env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("tools.json")));
    match beside_exe {
        Some(path) if !cfg!(debug_assertions) || path.is_file() => path,
        _ => "tools.json".into(),
    }
}

impl RuntimeConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let port = env::var("SPIXORD_PORT")
            .unwrap_or_else(|_| "43127".to_owned())
            .parse::<u16>()
            .context("SPIXORD_PORT must be a valid TCP port")?;

        if port == 0 {
            bail!("SPIXORD_PORT cannot be 0; the Artemis client uses a fixed port");
        }

        // Release builds bake in the deployed Artemis origin.
        let origins = setting(
            "SPIXORD_ALLOWED_ORIGINS",
            option_env!("SPIXORD_ALLOWED_ORIGINS"),
            "http://localhost,http://localhost:4200,http://127.0.0.1:4200",
        );

        let allowed_origins: HashSet<String> = origins
            .split(',')
            .map(str::trim)
            .filter(|origin| !origin.is_empty())
            .map(ToOwned::to_owned)
            .collect();

        if allowed_origins.is_empty() {
            bail!("SPIXORD_ALLOWED_ORIGINS must contain at least one exact origin");
        }

        let auth_url = setting(
            "SPIXORD_AUTH_URL",
            option_env!("SPIXORD_AUTH_URL"),
            "http://localhost",
        )
        .trim_end_matches('/')
        .to_owned();

        let tools_file = env::var_os("SPIXORD_TOOLS")
            .map(PathBuf::from)
            .unwrap_or_else(default_tools_file);

        Ok(Self {
            port,
            allowed_origins,
            auth_url,
            tools_file,
        })
    }
}
