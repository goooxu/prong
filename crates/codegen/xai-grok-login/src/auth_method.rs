//! Environment variable reader for configured model `env_key` fields.

/// Read a configured environment variable (`env_key` in `~/.prong/config.toml`).
pub fn read_env_var(name: &str) -> Result<String, std::env::VarError> {
    std::env::var(name)
}
