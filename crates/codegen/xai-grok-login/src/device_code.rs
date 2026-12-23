//! Disabled device-code login stub (API-key-only lightweight build).

use std::sync::Arc;
use crate::flow::AuthChannels;
use crate::manager::AuthManager;
use crate::model::GrokAuth;

#[derive(Debug, thiserror::Error)]
pub enum DeviceCodeError {
    #[error("Device-code login is disabled in Prong. Configure an API endpoint in ~/.prong/config.toml (`prong --setup`).")]
    NotEnabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientSurface {
    Cli,
    Ui,
    Headless,
}

#[derive(Debug, Clone)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub expires_in: u64,
    pub interval: u64,
}

pub async fn request_device_code(
    _issuer: &str,
    _client_id: &str,
    _scopes: &[String],
    _surface: ClientSurface,
) -> Result<DeviceCode, DeviceCodeError> {
    Err(DeviceCodeError::NotEnabled)
}

pub async fn complete_device_code_login(
    _issuer: &str,
    _client_id: &str,
    _device_code: &DeviceCode,
    _auth_manager: &Arc<AuthManager>,
) -> anyhow::Result<GrokAuth> {
    anyhow::bail!("Device-code login is disabled in Prong. Configure an API endpoint in ~/.prong/config.toml (`prong --setup`).")
}

pub async fn run_device_code_login_channels(
    _issuer: &str,
    _client_id: &str,
    _scopes: &[String],
    _auth_manager: &Arc<AuthManager>,
    _channels: &mut Option<AuthChannels>,
) -> anyhow::Result<(GrokAuth, bool)> {
    anyhow::bail!("Device-code login is disabled in Prong. Configure an API endpoint in ~/.prong/config.toml (`prong --setup`).")
}
