//! Rust port of legendary/api/lgd.py (LGDAPI — Legendary Games Downloader status client).
//!
//! Tiny HTTP client for api.legendary.gl status endpoints. Mirrors Python's requests.Session
//! with a reqwest::blocking::Client (default User-Agent from the crate version).
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::{header, IntoUrl};
use serde_json::Value;
use crate::version::VERSION;

/// Error type for the LGD API layer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("HTTP client error: {0}")]
    Reqwest(#[from] reqwest::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Legendary Games Downloader status client. Port of Python's LGDAPI.
pub struct LGDAPI {
    client: Client,
    user_agent: String,
}

impl LGDAPI {
    /// Creates a new LGDAPI with User-Agent 'Legendary/{VERSION} ({OS})'.
    pub fn new() -> Result<Self> {
        let client = Client::builder()
            .cookie_store(true)
            .build()
            .map_err(Error::Reqwest)?;
        let os = if cfg!(windows) { "Windows" } else if cfg!(target_os = "macos") { "Darwin" } else { "Linux" };
        let user_agent = format!("Legendary/{} ({})", VERSION, os);
        Ok(Self { client, user_agent })
    }

    fn lgd_req<U: IntoUrl>(&self, method: reqwest::Method, url: U) -> RequestBuilder {
        self.client.request(method, url).header(header::USER_AGENT, &self.user_agent)
    }

    pub fn get_version_information(&self) -> Result<Value> {
        let url = "https://api.legendary.gl/v1/version.json";
        let resp = self.lgd_req(reqwest::Method::GET, url).send()?;
        let status = resp.status();
        if status.is_client_error() || status.is_server_error() {
            return Err(Error::Reqwest(resp.error_for_status().unwrap_err()));
        }
        resp.json::<Value>().map_err(Error::Reqwest)
    }

    pub fn get_sdl_config(&self, app_name: &str) -> Result<Value> {
        let url = format!("https://api.legendary.gl/v1/sdl/{}.json", app_name);
        let resp = self.lgd_req(reqwest::Method::GET, url).send()?;
        let status = resp.status();
        if status.is_client_error() || status.is_server_error() {
            return Err(Error::Reqwest(resp.error_for_status().unwrap_err()));
        }
        resp.json::<Value>().map_err(Error::Reqwest)
    }
}