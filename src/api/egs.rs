//! Rust port of legendary/api/egs.py (EPCAPI — Epic Games Services HTTP client).
//!
//! Mirrors the Python requests.Session-based client with a reqwest::blocking::Client
//! (cookie store, default User-Agent, bearer-auth injection after login). All hosts and
//! default client credentials match the Python original.
//!
//! Deviations from the Python original:
//! - InvalidCredentialsError (src/models/exceptions.rs) carries no payload, so the EGS
//!   error code is logged and a plain InvalidCredentialsError is raised.
//! - resume_session cannot mutate the caller's session dict (&Value is immutable);
//!   the merged session JSON is returned instead, and self.user is updated.
//! - update_egs_params uses Value::get (no KeyError on missing keys) and treats only
//!   non-empty strings as truthy for version/label.
//! - get_auth_url percent-encodes with the urlencoding crate; its default encode set
//!   differs slightly from Python's urllib.parse.quote (it also encodes '/'), but the
//!   Epic auth URL's query values contain no path segments, so the resulting URL is
//!   the same URL.
//! - invalidate_session ignores the HTTP outcome, mirroring Python's _ = session.delete(...).
use std::time::Duration;
use bytes::Bytes;
use reqwest::blocking::{RequestBuilder, Response};
use reqwest::{header, IntoUrl, Method};
use serde_json::{json, Value};
use crate::models::exceptions::InvalidCredentialsError;
use crate::models::gql::{
    EGL_GAME_ACHIEVEMENTS_QUERY, EGL_GAME_ACHIEVEMENTS_USER_QUERY, UPLAY_CLAIM_QUERY,
    UPLAY_CODES_QUERY, UPLAY_REDEEM_QUERY,
};

// ---- EGS service hosts (mirrors legendary/api/egs.py) ----
const OAUTH_HOST: &str = "account-public-service-prod03.ol.epicgames.com";
const LAUNCHER_HOST: &str = "launcher-public-service-prod06.ol.epicgames.com";
const ENTITLEMENTS_HOST: &str = "entitlement-public-service-prod08.ol.epicgames.com";
const CATALOG_HOST: &str = "catalog-public-service-prod06.ol.epicgames.com";
const ECOMMERCE_HOST: &str = "ecommerceintegration-public-service-ecomprod02.ol.epicgames.com";
const DATASTORAGE_HOST: &str = "datastorage-public-service-liveegs.live.use1a.on.epicgames.com";
const LIBRARY_HOST: &str = "library-service.live.use1a.on.epicgames.com";
const STORE_GQL_HOST: &str = "launcher.store.epicgames.com";
const ARTIFACT_SERVICE_HOST: &str = "artifact-public-service-prod.beee.live.use1a.on.epicgames.com";

// ---- Defaults (mirrors legendary/api/egs.py class attributes) ----
const DEFAULT_USER_AGENT: &str =
    "UELauncher/11.0.1-14907503+++Portal+Release-Live Windows/10.0.19041.1.256.64bit";
const DEFAULT_STORE_USER_AGENT: &str = "EpicGamesLauncher/14.0.8-22004686+++Portal+Release-Live";
const DEFAULT_USER_BASIC: &str = "34a02cf8f4414e29b15921876da36f9a";
const DEFAULT_PW_BASIC: &str = "daafbccc737745039dffe53d94fc76cf";
const DEFAULT_LABEL: &str = "Live-EternalKnight";

/// Error type for the EGS API layer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("HTTP client error: {0}")]
    Reqwest(#[from] reqwest::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid header value: {0}")]
    InvalidHeader(String),
    #[error("invalid credentials")]
    InvalidCredentials(#[from] InvalidCredentialsError),
    #[error("not logged in (no user session)")]
    NotLoggedIn,
    #[error("at least one token type must be specified")]
    MissingCredentials,
}
pub type Result<T> = std::result::Result<T, Error>;

/// Epic Games Services HTTP client. Port of Python's EPCAPI.
pub struct EPCAPI {
    client: reqwest::blocking::Client,
    /// Unauthenticated session client. Mirrors Python's unauth_session, which is created
    /// but unused by egs.py itself; kept for API parity.
    #[allow(dead_code)]
    unauth_client: reqwest::blocking::Client,
    user_basic: String,
    pw_basic: String,
    label: String,
    user_agent: String,
    store_user_agent: String,
    access_token: Option<String>,
    user: Option<Value>,
    language_code: String,
    country_code: String,
    request_timeout: Option<Duration>,
}

impl EPCAPI {
    /// Creates a new EPCAPI. timeout of None (or <= 0.0) means no request timeout,
    /// mirroring timeout if timeout > 0 else None.
    pub fn new(lc: Option<&str>, cc: Option<&str>, timeout: Option<f64>) -> Result<Self> {
        let language_code = lc.unwrap_or("en").to_string();
        let country_code = cc.unwrap_or("US").to_string();
        let request_timeout = timeout.filter(|&t| t > 0.0).map(Duration::from_secs_f64);
        Ok(Self {
            client: Self::build_client()?,
            unauth_client: Self::build_client()?,
            user_basic: DEFAULT_USER_BASIC.to_string(),
            pw_basic: DEFAULT_PW_BASIC.to_string(),
            label: DEFAULT_LABEL.to_string(),
            user_agent: DEFAULT_USER_AGENT.to_string(),
            store_user_agent: DEFAULT_STORE_USER_AGENT.to_string(),
            access_token: None,
            user: None,
            language_code,
            country_code,
            request_timeout,
        })
    }

    fn build_client() -> Result<reqwest::blocking::Client> {
        reqwest::blocking::Client::builder()
            .cookie_store(true)
            .build()
            .map_err(Error::Reqwest)
    }

    /// Builds a request on the authenticated client, injecting the current User-Agent and
    /// bearer token (if logged in). Mirrors Python's self.session headers/auth.
    fn egs_req<U: IntoUrl>(&self, method: Method, url: U) -> RequestBuilder {
        let mut req = self
            .client
            .request(method, url)
            .header(header::USER_AGENT, &self.user_agent);
        if let Some(token) = self.access_token.as_deref() {
            req = req.bearer_auth(token);
        }
        req
    }

    /// Applies an optional timeout to a RequestBuilder. Mirrors Python's conditional
    /// `timeout=self.request_timeout` (None means no timeout).
    fn timeout_opt(req: RequestBuilder, timeout: Option<Duration>) -> RequestBuilder {
        match timeout {
            Some(d) => req.timeout(d),
            None => req,
        }
    }

    /// Python: r.raise_for_status() then r.json().
    fn take_json(resp: Response) -> Result<Value> {
        let status = resp.status();
        if status.is_client_error() || status.is_server_error() {
            return Err(Error::Reqwest(resp.error_for_status().unwrap_err()));
        }
        resp.json::<Value>().map_err(Error::Reqwest)
    }

    /// Python: r.raise_for_status() then r.content (raw bytes).
    fn take_bytes(resp: Response) -> Result<Bytes> {
        let status = resp.status();
        if status.is_client_error() || status.is_server_error() {
            return Err(Error::Reqwest(resp.error_for_status().unwrap_err()));
        }
        resp.bytes().map_err(Error::Reqwest)
    }

    // ---- session / auth ----

    pub fn get_auth_url(&self) -> String {
        let login_url = "https://www.epicgames.com/id/login?redirectUrl=";
        let redirect_url = format!(
            "https://www.epicgames.com/id/api/redirect?clientId={}&responseType=code",
            self.user_basic,
        );
        format!("{}{}", login_url, urlencoding::encode(&redirect_url))
    }

    /// Mirrors update_egs_params: updates User-Agent, label and OAuth client credentials.
    pub fn update_egs_params(&mut self, egs_params: &Value) {
        if let Some(version) = egs_params.get("version").and_then(|v| v.as_str()) {
            if !version.is_empty() {
                self.user_agent =
                    format!("UELauncher/{} Windows/10.0.19041.1.256.64bit", version);
                self.store_user_agent = format!("EpicGamesLauncher/{}", version);
            }
        }
        if let Some(label) = egs_params.get("label").and_then(|v| v.as_str()) {
            if !label.is_empty() {
                self.label = label.to_string();
            }
        }
        if egs_params.get("client_id").is_some() && egs_params.get("client_secret").is_some() {
            self.user_basic = egs_params["client_id"].as_str().unwrap_or("").to_string();
            self.pw_basic = egs_params["client_secret"].as_str().unwrap_or("").to_string();
        }
    }

    pub fn resume_session(&mut self, session: &Value) -> Result<Value> {
        self.access_token = session
            .get("access_token")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let url = format!("https://{}/account/api/oauth/verify", OAUTH_HOST);
        let resp = Self::timeout_opt(
            self.egs_req(Method::GET, &url),
            self.request_timeout,
        )
        .send()?;
        if resp.status().is_server_error() {
            return Err(Error::Reqwest(resp.error_for_status().unwrap_err()));
        }
        let j: Value = resp.json().map_err(Error::Reqwest)?;
        if j.get("errorMessage").is_some() {
            let code = j
                .get("errorCode")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            log::warn!(target: "EPCAPI", "Login to EGS API failed with errorCode: {}", code);
            return Err(Error::InvalidCredentials(InvalidCredentialsError));
        }
        // Python mutates the caller's session dict here; Rust returns the merged JSON instead.
        self.user = Some(j.clone());
        Ok(j)
    }

    pub fn start_session(
        &mut self,
        refresh_token: Option<&str>,
        exchange_token: Option<&str>,
        authorization_code: Option<&str>,
        client_credentials: bool,
    ) -> Result<Value> {
        let (grant_type, extra) = if let Some(token) = refresh_token {
            ("refresh_token", json!({ "refresh_token": token }))
        } else if let Some(token) = exchange_token {
            ("exchange_code", json!({ "exchange_code": token }))
        } else if let Some(code) = authorization_code {
            ("authorization_code", json!({ "code": code }))
        } else if client_credentials {
            ("client_credentials", Value::Null)
        } else {
            return Err(Error::MissingCredentials);
        };

        let mut params = json!({});
        let obj = params.as_object_mut().expect("json!({}) is an object");
        obj.insert("grant_type".to_string(), grant_type.into());
        obj.insert("token_type".to_string(), "eg1".into());
        if let Some(extra_obj) = extra.as_object() {
            for (key, value) in extra_obj {
                obj.insert(key.clone(), value.clone());
            }
        }

        let url = format!("https://{}/account/api/oauth/token", OAUTH_HOST);
        let resp = Self::timeout_opt(
            self.egs_req(Method::POST, &url)
                .basic_auth(&self.user_basic, Some(&self.pw_basic))
                .form(&params),
            self.request_timeout,
        )
        .send()?;
        if resp.status().is_server_error() {
            return Err(Error::Reqwest(resp.error_for_status().unwrap_err()));
        }
        let is_client_error = resp.status().is_client_error();
        let j: Value = resp.json().map_err(Error::Reqwest)?;
        if let Some(code) = j.get("errorCode").and_then(|v| v.as_str()) {
            if code == "errors.com.epicgames.oauth.corrective_action_required" {
                let action = j
                    .get("correctiveAction")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let cont = j
                    .get("continuationUrl")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let msg = j
                    .get("errorMessage")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                log::error!(

                    target: "EPCAPI",

                    "{} ({}), open the following URL to take action: {}",

                    msg,

                    action,

                    cont

                );
            } else {
                let msg = j
                    .get("errorMessage")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                log::error!(target: "EPCAPI", "Login to EGS API failed with errorCode: {}", msg);
            }
            return Err(Error::InvalidCredentials(InvalidCredentialsError));
        }
        if is_client_error {
            log::error!(

                target: "EPCAPI",

                "EGS API responded with status but no error in response",

            );
            return Err(Error::InvalidCredentials(InvalidCredentialsError));
        }
        self.access_token = j
            .get("access_token")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        if !client_credentials {
            self.user = Some(j.clone());
        }
        Ok(j)
    }

    /// Unused in the Python tree, kept for API parity. Ignores the HTTP outcome like Python.
    pub fn invalidate_session(&self) -> Result<()> {
        let token = self.access_token.as_deref().unwrap_or("");
        let url = format!(

            "https://{}/account/api/oauth/sessions/kill/{}",

            OAUTH_HOST,

            token,

        );
        let _ = Self::timeout_opt(

            self.egs_req(Method::DELETE, &url),

            self.request_timeout,

        )

        .send();
        Ok(())
    }

    // ---- entitlements / tokens ----

    pub fn get_game_token(&self) -> Result<Value> {
        let url = format!("https://{}/account/api/oauth/exchange", OAUTH_HOST);
        Self::take_json(Self::timeout_opt(

            self.egs_req(Method::GET, &url),

            self.request_timeout,

        )

        .send()?)
    }

    pub fn get_ownership_token(&self, namespace: &str, catalog_item_id: &str) -> Result<Bytes> {
        let user_id = self.user_id()?;
        let url = format!(

            "https://{}/ecommerceintegration/api/public/platforms/EPIC/identities/{}/ownershipToken",

            ECOMMERCE_HOST,

            user_id,

        );
        let body = json!({ "nsCatalogItemId": format!("{}:{}", namespace, catalog_item_id) });
        Self::take_bytes(Self::timeout_opt(

            self.egs_req(Method::POST, &url)

                .form(&body),

            self.request_timeout,

        )

        .send()?)
    }

    pub fn get_external_auths(&self) -> Result<Value> {
        let user_id = self.user_id()?;
        let url = format!(

            "https://{}/account/api/public/account/{}/externalAuths",

            OAUTH_HOST,

            user_id,

        );
        Self::take_json(Self::timeout_opt(

            self.egs_req(Method::GET, &url),

            self.request_timeout,

        )

        .send()?)
    }

    fn user_id(&self) -> Result<&str> {
        self.user
            .as_ref()

            .and_then(|u| u.get("account_id").and_then(|v| v.as_str()))

            .ok_or(Error::NotLoggedIn)

    }

    // ---- launcher / catalog ----

    pub fn get_game_assets(&self, platform: &str, label: &str) -> Result<Value> {
        let url = format!("https://{}/launcher/api/public/assets/{}", LAUNCHER_HOST, platform);
        Self::take_json(Self::timeout_opt(

            self.egs_req(Method::GET, &url)

                .query(&json!({ "label": label })),

            self.request_timeout,

        )

        .send()?)
    }

    pub fn get_game_manifest(

        &self,
        namespace: &str,
        catalog_item_id: &str,
        app_name: &str,
        platform: &str,
        label: &str,
    ) -> Result<Value> {
        let url = format!(

            "https://{}/launcher/api/public/assets/v2/platform/{}/namespace/{}/catalogItem/{}/app/{}/label/{}",

            LAUNCHER_HOST,

            platform,

            namespace,

            catalog_item_id,

            app_name,

            label,

        );
        Self::take_json(Self::timeout_opt(

            self.egs_req(Method::GET, &url),

            self.request_timeout,

        )

        .send()?)
    }

    pub fn get_launcher_manifests(&self, platform: &str, label: Option<&str>) -> Result<Value> {
        let label = label.unwrap_or(&self.label);
        let url = format!(

            "https://{}/launcher/api/public/assets/v2/platform/{}/launcher",

            LAUNCHER_HOST,

            platform,

        );
        Self::take_json(Self::timeout_opt(

            self.egs_req(Method::GET, &url)

                .query(&json!({ "label": label })),

            self.request_timeout,

        )

        .send()?)
    }

    pub fn get_user_entitlements(&self, start: u64) -> Result<Value> {
        let user_id = self.user_id()?;
        let url = format!(

            "https://{}/entitlement/api/account/{}/entitlements",

            ENTITLEMENTS_HOST,

            user_id,

        );
        Self::take_json(Self::timeout_opt(

            self.egs_req(Method::GET, &url)

                .query(&json!({ "start": start, "count": 1000 })),

            self.request_timeout,

        )

        .send()?)
    }

    pub fn get_user_entitlements_full(&self) -> Result<Vec<Value>> {
        let mut ret = Vec::new();
        loop {
            let resp = Self::take_json(Self::timeout_opt(

                self.egs_req(Method::GET, &format!(

                    "https://{}/entitlement/api/account/{}/entitlements",

                    ENTITLEMENTS_HOST,

                    self.user_id()?,
                ))
                .query(&json!({ "start": ret.len(), "count": 1000 })),

                self.request_timeout,

            )

            .send()?)?;
            let page_len = resp.as_array().map_or(0, |a| a.len());
            if let Some(page) = resp.as_array() {
                ret.extend(page.iter().cloned());
            }
            if page_len < 1000 {
                break;
            }
        }
        Ok(ret)
    }

    pub fn get_game_info(

        &self,
        namespace: &str,
        catalog_item_id: &str,
        timeout: Option<f64>,

    ) -> Result<Option<Value>> {
        let url = format!(

            "https://{}/catalog/api/shared/namespace/{}/bulk/items",

            CATALOG_HOST,

            namespace,

        );
        let timeout = timeout.map(Duration::from_secs_f64).or(self.request_timeout);
        let j: Value = Self::take_json(Self::timeout_opt(

            self.egs_req(Method::GET, &url)

                .query(&json!({

                    "id": catalog_item_id,

                    "includeDLCDetails": true,

                    "includeMainGameDetails": true,

                    "country": self.country_code,

                    "locale": self.language_code,

                })),

            timeout,

        )

        .send()?)?;
        Ok(j.get(catalog_item_id).cloned())
    }

    // ---- artifact service / by-ticket manifests ----

    pub fn get_artifact_service_ticket(

        &self,
        sandbox_id: &str,
        artifact_id: &str,
        label: &str,
        platform: &str,

    ) -> Result<Value> {
        let url = format!(

            "https://{}/artifact-service/api/public/v1/dependency/sandbox/{}/artifact/{}/ticket",

            ARTIFACT_SERVICE_HOST,

            sandbox_id,

            artifact_id,

        );
        let body = json!({ "label": label, "expiresInSeconds": 300, "platform": platform });
        Self::take_json(Self::timeout_opt(

            self.egs_req(Method::POST, &url)

                .json(&body)

                .query(&json!({ "useSandboxAwareLabel": "false" })),

            self.request_timeout,

        )

        .send()?)
    }

    pub fn get_game_manifest_by_ticket(

        &self,
        artifact_id: &str,
        signed_ticket: &str,
        label: &str,
        platform: &str,

    ) -> Result<Value> {
        let url = format!(

            "https://{}/launcher/api/public/assets/v2/by-ticket/app/{}",

            LAUNCHER_HOST,

            artifact_id,

        );
        let body = json!({ "platform": platform, "label": label, "signedTicket": signed_ticket });
        Self::take_json(Self::timeout_opt(

            self.egs_req(Method::POST, &url)

                .json(&body),

            self.request_timeout,

        )

        .send()?)
    }

    // ---- library ----

    pub fn get_library_items(&self, include_metadata: bool) -> Result<Vec<Value>> {
        let url = format!("https://{}/library/api/public/items", LIBRARY_HOST);
        let mut records = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut params = json!({});
            let obj = params.as_object_mut().expect("json!({}) is an object");
            obj.insert("includeMetadata".to_string(), include_metadata.into());
            if let Some(c) = &cursor {
                obj.insert("cursor".to_string(), c.clone().into());
            }
            let resp = Self::timeout_opt(

                self.egs_req(Method::GET, &url)

                    .query(&params),

                self.request_timeout,

            )

            .send()?;
            let j: Value = Self::take_json(resp)?;
            if let Some(page) = j.get("records").and_then(|v| v.as_array()) {
                records.extend(page.iter().cloned());
            }
            cursor = j

                .get("responseMetadata")

                .and_then(|m| m.get("nextCursor"))

                .and_then(|v| v.as_str())

                .map(|s| s.to_string());
            if cursor.is_none() {
                break;
            }
        }
        Ok(records)
    }

    // ---- store GraphQL ----

    fn store_graphql(&self, query: &str, variables: Value) -> Result<Value> {
        let url = format!("https://{}/graphql", STORE_GQL_HOST);
        let mut req = self

            .client

            .request(Method::POST, &url)

            .header(header::USER_AGENT, &self.store_user_agent);
        if let Some(token) = self.access_token.as_deref() {
            req = req.bearer_auth(token);
        }
        let resp = Self::timeout_opt(

            req.json(&json!({ "query": query, "variables": variables })),

            self.request_timeout,

        )

        .send()?;
        Self::take_json(resp)
    }

    pub fn get_game_achievements(&self, namespace: &str) -> Result<Value> {
        let variables = json!({ "sandboxId": namespace, "locale": self.language_code });
        self.store_graphql(EGL_GAME_ACHIEVEMENTS_QUERY, variables)
    }

    pub fn get_game_achievements_user(&self, namespace: &str) -> Result<Value> {
        let user_id = self.user_id()?;
        let variables = json!({

            "sandboxId": namespace,

            "epicAccountId": user_id,

            "locale": self.language_code,

        });
        self.store_graphql(EGL_GAME_ACHIEVEMENTS_USER_QUERY, variables)
    }

    // ---- datastorage / cloud saves ----

    pub fn get_user_cloud_saves(

        &self,
        app_name: &str,
        manifests: bool,
        filenames: Option<Vec<String>>,

    ) -> Result<Value> {
        let suffix = if manifests { "/manifests/" } else { "/" };
        let path = if app_name.is_empty() {
            suffix.to_string()
        } else {
            format!("{}{}", app_name, suffix)
        };
        let user_id = self.user_id()?;
        let url = format!(

            "https://{}/api/v1/access/egstore/savesync/{}{}",

            DATASTORAGE_HOST,

            user_id,

            path,

        );
        match filenames {
            Some(files) => {
                let resp = Self::timeout_opt(

                    self.egs_req(Method::POST, &url)

                        .json(&json!({ "files": files })),

                    self.request_timeout,

                )

                .send()?;
                Self::take_json(resp)
            }
            None => Self::take_json(

                Self::timeout_opt(

                    self.egs_req(Method::GET, &url),

                    self.request_timeout,

                )

                .send()?,

            ),
        }
    }

    pub fn create_game_cloud_saves(&self, app_name: &str, filenames: Vec<String>) -> Result<Value> {
        self.get_user_cloud_saves(app_name, false, Some(filenames))
    }

    pub fn delete_game_cloud_save_file(&self, path: &str) -> Result<()> {
        let url = format!(

            "https://{}/api/v1/data/egstore/{}",

            DATASTORAGE_HOST,

            path,

        );
        let resp = Self::timeout_opt(

            self.egs_req(Method::DELETE, &url),

            self.request_timeout,

        )

        .send()?;
        let status = resp.status();
        if status.is_client_error() || status.is_server_error() {
            return Err(Error::Reqwest(resp.error_for_status().unwrap_err()));
        }
        Ok(())
    }

    // ---- store uplay (GraphQL) ----

    pub fn store_get_uplay_codes(&self) -> Result<Value> {
        let user_id = self.user_id()?;
        let variables = json!({ "accountId": user_id });
        self.store_graphql(UPLAY_CODES_QUERY, variables)
    }

    pub fn store_claim_uplay_code(&self, uplay_id: &str, game_id: &str) -> Result<Value> {
        let user_id = self.user_id()?;
        let variables = json!({

            "accountId": user_id,

            "uplayAccountId": uplay_id,

            "gameId": game_id,

        });
        self.store_graphql(UPLAY_CLAIM_QUERY, variables)
    }

    pub fn store_redeem_uplay_codes(&self, uplay_id: &str) -> Result<Value> {
        let user_id = self.user_id()?;
        let variables = json!({

            "accountId": user_id,

            "uplayAccountId": uplay_id,

        });
        self.store_graphql(UPLAY_REDEEM_QUERY, variables)
    }

    /// Unauthenticated GET, mirroring Python's `unauth_session.get(url)`
    /// (core.py cloud-save read links at core.py:1221/1243/1298/1435/1457).
    /// Returns (status, body). No explicit timeout, matching Python's
    /// unauth_session default (requests has none unless passed).
    pub fn unauth_get(&self, url: &str) -> Result<(u16, Vec<u8>)> {
        let resp = self.unauth_client.get(url).send()?;
        let status = resp.status().as_u16();
        let body = resp.bytes()?.to_vec();
        Ok((status, body))
    }

    /// Unauthenticated PUT, mirroring Python's `unauth_session.put(url, data=...)`
    /// (core.py cloud-save write link at core.py:1178). Python does not check
    /// the response status here; neither does this port.
    pub fn unauth_put(&self, url: &str, data: Vec<u8>) -> Result<()> {
        let _resp = self.unauth_client.put(url).body(data).send()?;
        Ok(())
    }
}
