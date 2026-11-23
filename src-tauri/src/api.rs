//! Local control API for scripts and external tools.
//!
//! These routes are served by the embedded warp server that also handles the
//! single-instance protocol, so they share its loopback-only listener and the
//! port recorded in `singleton-instance.json`.
//!
//! The API is unauthenticated for now: it is reachable only from the local
//! machine. Every mutating route requires `Content-Type: application/json`,
//! so a browser cannot trigger it with a simple cross-origin request (the
//! preflight such a request needs gets no CORS answer).

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tauri_plugin_mihomo::models::Proxies;
use warp::http::header::{CONTENT_TYPE, HeaderValue};
use warp::http::{Response, StatusCode};
use warp::{Filter, Rejection};

use crate::cmd;
use crate::config::{Config, PrfExtra, PrfItem, PrfOption};
use crate::core::handle::Handle;
use crate::feat;

/// Largest accepted request body.
const MAX_BODY_BYTES: u64 = 64 * 1024;

/// One subscription from the profile list.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SubscriptionSummary {
    uid: String,
    name: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    url: Option<String>,
    updated: Option<u64>,
    current: bool,
    extra: Option<PrfExtra>,
}

/// Reference to the subscription an operation acted on.
#[derive(Debug, Serialize)]
pub(crate) struct SubscriptionRef {
    uid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

/// One proxy group from the running core.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ServerGroup {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    now: Option<String>,
    members: Vec<ServerMember>,
}

/// One member inside a proxy group.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ServerMember {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    alive: bool,
    delay: Option<u16>,
}

/// Body of `POST /api/subscriptions`.
#[derive(Debug, Deserialize)]
pub(crate) struct AddSubscriptionRequest {
    url: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    option: Option<PrfOption>,
}

/// Body of `POST /api/servers/select`.
#[derive(Debug, Deserialize)]
pub(crate) struct SelectServerRequest {
    group: String,
    node: String,
}

/// Success body of `POST /api/servers/select`.
#[derive(Debug, Serialize)]
pub(crate) struct SelectServerResponse {
    group: String,
    node: String,
}

/// JSON body of every failed API response.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ApiError {
    code: &'static str,
    message: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct SubscriptionList {
    subscriptions: Vec<SubscriptionSummary>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ServerList {
    groups: Vec<ServerGroup>,
}

impl From<feat::ImportProfileError> for ApiError {
    fn from(error: feat::ImportProfileError) -> Self {
        match error {
            feat::ImportProfileError::Fetch(err) => Self::upstream(format!("{err:#}")),
            feat::ImportProfileError::Store(err) => Self::internal(format!("{err:#}")),
        }
    }
}

impl ApiError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn invalid_request(message: impl Into<String>) -> Self {
        Self::new("INVALID_REQUEST", message)
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self::new("NOT_FOUND", message)
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self::new("NOT_READY", message)
    }

    fn upstream(message: impl Into<String>) -> Self {
        Self::new("UPSTREAM_FAILED", message)
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new("INTERNAL_ERROR", message)
    }

    fn status(&self) -> StatusCode {
        match self.code {
            "INVALID_REQUEST" => StatusCode::BAD_REQUEST,
            "NOT_FOUND" => StatusCode::NOT_FOUND,
            "NOT_READY" => StatusCode::SERVICE_UNAVAILABLE,
            "UPSTREAM_FAILED" => StatusCode::BAD_GATEWAY,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn into_response(self) -> Response<String> {
        json_response(self.status(), &self)
    }
}

/// Storage-side operations the control API exposes.
///
/// The trait keeps the route layer testable without a running app.
#[async_trait]
pub(crate) trait ApiBackend: Send + Sync + 'static {
    async fn list_subscriptions(&self) -> Result<Vec<SubscriptionSummary>, ApiError>;
    async fn add_subscription(&self, request: AddSubscriptionRequest) -> Result<SubscriptionRef, ApiError>;
    async fn delete_subscription(&self, uid: &str) -> Result<SubscriptionRef, ApiError>;
    async fn refresh_subscription(&self, uid: &str) -> Result<SubscriptionRef, ApiError>;
    async fn list_servers(&self) -> Result<Vec<ServerGroup>, ApiError>;
    async fn refresh_servers(&self) -> Result<Vec<ServerGroup>, ApiError>;
    async fn select_server(&self, request: SelectServerRequest) -> Result<(), ApiError>;
}

/// Backend backed by the running application state.
pub(crate) struct AppBackend;

#[async_trait]
impl ApiBackend for AppBackend {
    async fn list_subscriptions(&self) -> Result<Vec<SubscriptionSummary>, ApiError> {
        ensure_ready()?;
        let profiles = Config::profiles().await;
        let data = profiles.data_arc();
        let current = data.current.clone();
        Ok(data
            .items
            .iter()
            .flatten()
            .filter_map(|item| subscription_summary(item, current.as_deref()))
            .collect())
    }

    async fn add_subscription(&self, request: AddSubscriptionRequest) -> Result<SubscriptionRef, ApiError> {
        ensure_ready()?;
        let uid = feat::import_remote_profile(&request.url, request.name.as_deref(), request.option.as_ref()).await?;
        let name = profile_name(&uid).await.or(request.name);
        Ok(SubscriptionRef { uid, name })
    }

    async fn delete_subscription(&self, uid: &str) -> Result<SubscriptionRef, ApiError> {
        ensure_ready()?;
        ensure_profile_exists(uid).await?;
        cmd::delete_profile(uid.to_owned())
            .await
            .map_err(|failure| ApiError::internal(failure.detail))?;
        Ok(SubscriptionRef {
            uid: uid.to_owned(),
            name: None,
        })
    }

    async fn refresh_subscription(&self, uid: &str) -> Result<SubscriptionRef, ApiError> {
        ensure_ready()?;
        ensure_profile_exists(uid).await?;
        cmd::update_profile(uid.to_owned(), None)
            .await
            .map_err(update_failure)?;
        Ok(SubscriptionRef {
            uid: uid.to_owned(),
            name: None,
        })
    }

    async fn list_servers(&self) -> Result<Vec<ServerGroup>, ApiError> {
        ensure_ready()?;
        let proxies = core_proxies().await?;
        Ok(server_groups(&proxies))
    }

    async fn refresh_servers(&self) -> Result<Vec<ServerGroup>, ApiError> {
        ensure_ready()?;
        let current = active_profile_uid()
            .await
            .ok_or_else(|| ApiError::invalid_request("当前没有激活的订阅"))?;
        cmd::update_profile(current, None).await.map_err(update_failure)?;
        self.list_servers().await
    }

    async fn select_server(&self, request: SelectServerRequest) -> Result<(), ApiError> {
        ensure_ready()?;
        let proxies = core_proxies().await?;
        if !group_contains_server(&proxies, &request.group, &request.node) {
            return Err(ApiError::not_found(format!(
                "策略组或节点不存在：{} / {}",
                request.group, request.node
            )));
        }
        cmd::switch_proxy_node(request.group, request.node, false)
            .await
            .map_err(|failure| ApiError::internal(failure.detail))?;
        Ok(())
    }
}

fn ensure_ready() -> Result<(), ApiError> {
    if crate::APP_HANDLE.get().is_none() {
        return Err(ApiError::unavailable("应用尚未就绪，请稍后重试"));
    }
    Ok(())
}

async fn ensure_profile_exists(uid: &str) -> Result<(), ApiError> {
    let profiles = Config::profiles().await;
    let exists = profiles
        .data_arc()
        .items
        .iter()
        .flatten()
        .any(|item| item.uid.as_deref() == Some(uid));
    if exists {
        Ok(())
    } else {
        Err(ApiError::not_found(format!("订阅不存在：{uid}")))
    }
}

async fn active_profile_uid() -> Option<String> {
    let profiles = Config::profiles().await;
    profiles.data_arc().current.as_ref().map(|uid| uid.as_str().to_owned())
}

async fn profile_name(uid: &str) -> Option<String> {
    let profiles = Config::profiles().await;
    profiles
        .data_arc()
        .items
        .iter()
        .flatten()
        .find(|item| item.uid.as_deref() == Some(uid))
        .and_then(|item| item.name.as_ref().map(|name| name.as_str().to_owned()))
}

async fn core_proxies() -> Result<Proxies, ApiError> {
    Handle::mihomo()
        .get_proxies()
        .await
        .map_err(|error| ApiError::unavailable(error.to_string()))
}

fn subscription_summary(item: &PrfItem, current: Option<&str>) -> Option<SubscriptionSummary> {
    let uid = item.uid.as_deref()?.to_owned();
    Some(SubscriptionSummary {
        uid: uid.clone(),
        name: item.name.as_deref().map(str::to_owned),
        kind: item.itype.as_deref().map(str::to_owned),
        url: item.url.as_deref().map(str::to_owned),
        updated: item.updated.map(|updated| updated as u64),
        current: current == Some(uid.as_str()),
        extra: item.extra,
    })
}

fn server_groups(proxies: &Proxies) -> Vec<ServerGroup> {
    let mut groups: Vec<ServerGroup> = proxies
        .proxies
        .iter()
        .filter(|(name, proxy)| *name != "GLOBAL" && proxy.all.is_some())
        .map(|(name, proxy)| ServerGroup {
            name: name.clone(),
            kind: proxy.proxy_type.as_str().to_owned(),
            now: proxy.now.clone(),
            members: proxy
                .all
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|member| server_member(proxies, member))
                .collect(),
        })
        .collect();
    groups.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    groups
}

fn server_member(proxies: &Proxies, name: &str) -> ServerMember {
    match proxies.proxies.get(name) {
        Some(proxy) => ServerMember {
            name: name.to_owned(),
            kind: proxy.proxy_type.as_str().to_owned(),
            alive: proxy.alive,
            delay: proxy.history.last().map(|entry| entry.delay),
        },
        None => ServerMember {
            name: name.to_owned(),
            kind: "Unknown".to_owned(),
            alive: false,
            delay: None,
        },
    }
}

fn group_contains_server(proxies: &Proxies, group: &str, node: &str) -> bool {
    proxies.proxies.get(group).is_some_and(|group| {
        group
            .all
            .as_ref()
            .is_some_and(|members| members.iter().any(|member| *member == node))
    })
}

/// feat::update_profile reports `订阅已保存，但未能确认已应用到内核` only after
/// the download succeeded, so that failure stays internal while every other
/// update failure comes from the remote fetch.
fn update_failure(failure: cmd::CommandFailure) -> ApiError {
    if failure.detail.contains("未能确认已应用到内核") {
        ApiError::internal(failure.detail)
    } else {
        ApiError::upstream(failure.detail)
    }
}

fn json_response(status: StatusCode, body: &impl Serialize) -> Response<String> {
    let mut response = Response::new(serde_json::to_string(body).unwrap_or_default());
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

fn result_response<T: Serialize>(result: Result<T, ApiError>, ok_status: StatusCode) -> Response<String> {
    match result {
        Ok(payload) => json_response(ok_status, &payload),
        Err(error) => error.into_response(),
    }
}

/// Requires `Content-Type: application/json` on mutating routes so a browser
/// cannot trigger them with a simple (non-preflighted) cross-origin request.
fn require_json_content_type(content_type: Option<&String>) -> Result<(), ApiError> {
    let is_json = content_type.is_some_and(|value| {
        value
            .split(';')
            .next()
            .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("application/json"))
    });
    if is_json {
        Ok(())
    } else {
        Err(ApiError::invalid_request("请求头需要 Content-Type: application/json"))
    }
}

/// Builds the `/api/...` routes served by the embedded server.
pub(crate) fn routes(
    backend: Arc<dyn ApiBackend>,
) -> impl Filter<Extract = (Response<String>,), Error = Rejection> + Clone {
    let list_subscriptions = {
        let backend = Arc::clone(&backend);
        warp::path!("api" / "subscriptions").and(warp::get()).and_then(move || {
            let backend = Arc::clone(&backend);
            async move {
                let list = match backend.list_subscriptions().await {
                    Ok(subscriptions) => SubscriptionList { subscriptions },
                    Err(error) => return Ok::<_, Rejection>(error.into_response()),
                };
                Ok::<_, Rejection>(result_response(Ok(list), StatusCode::OK))
            }
        })
    };

    let add_subscription = {
        let backend = Arc::clone(&backend);
        warp::path!("api" / "subscriptions")
            .and(warp::post())
            .and(warp::header::optional::<String>("content-type"))
            .and(warp::body::content_length_limit(MAX_BODY_BYTES))
            .and(warp::body::bytes())
            .and_then(move |content_type: Option<String>, body: Bytes| {
                let backend = Arc::clone(&backend);
                async move {
                    if let Err(error) = require_json_content_type(content_type.as_ref()) {
                        return Ok::<_, Rejection>(error.into_response());
                    }
                    let request = match serde_json::from_slice::<AddSubscriptionRequest>(&body) {
                        Ok(request) => request,
                        Err(error) => {
                            return Ok::<_, Rejection>(
                                ApiError::invalid_request(format!("请求体不是合法的 JSON：{error}")).into_response(),
                            );
                        }
                    };
                    let subscription = backend.add_subscription(request).await;
                    Ok::<_, Rejection>(result_response(subscription, StatusCode::CREATED))
                }
            })
    };

    let delete_subscription = {
        let backend = Arc::clone(&backend);
        warp::path!("api" / "subscriptions" / String)
            .and(warp::delete())
            .and_then(move |uid: String| {
                let backend = Arc::clone(&backend);
                async move {
                    let subscription = backend.delete_subscription(&uid).await;
                    Ok::<_, Rejection>(result_response(subscription, StatusCode::OK))
                }
            })
    };

    let refresh_subscription = {
        let backend = Arc::clone(&backend);
        warp::path!("api" / "subscriptions" / String / "refresh")
            .and(warp::post())
            .and(warp::header::optional::<String>("content-type"))
            .and_then(move |uid: String, content_type: Option<String>| {
                let backend = Arc::clone(&backend);
                async move {
                    if let Err(error) = require_json_content_type(content_type.as_ref()) {
                        return Ok::<_, Rejection>(error.into_response());
                    }
                    let subscription = backend.refresh_subscription(&uid).await;
                    Ok::<_, Rejection>(result_response(subscription, StatusCode::OK))
                }
            })
    };

    let list_servers = {
        let backend = Arc::clone(&backend);
        warp::path!("api" / "servers").and(warp::get()).and_then(move || {
            let backend = Arc::clone(&backend);
            async move {
                let list = match backend.list_servers().await {
                    Ok(groups) => ServerList { groups },
                    Err(error) => return Ok::<_, Rejection>(error.into_response()),
                };
                Ok::<_, Rejection>(result_response(Ok(list), StatusCode::OK))
            }
        })
    };

    let refresh_servers = {
        let backend = Arc::clone(&backend);
        warp::path!("api" / "servers" / "refresh")
            .and(warp::post())
            .and(warp::header::optional::<String>("content-type"))
            .and_then(move |content_type: Option<String>| {
                let backend = Arc::clone(&backend);
                async move {
                    if let Err(error) = require_json_content_type(content_type.as_ref()) {
                        return Ok::<_, Rejection>(error.into_response());
                    }
                    let list = match backend.refresh_servers().await {
                        Ok(groups) => ServerList { groups },
                        Err(error) => return Ok::<_, Rejection>(error.into_response()),
                    };
                    Ok::<_, Rejection>(result_response(Ok(list), StatusCode::OK))
                }
            })
    };

    let select_server = {
        let backend = Arc::clone(&backend);
        warp::path!("api" / "servers" / "select")
            .and(warp::post())
            .and(warp::header::optional::<String>("content-type"))
            .and(warp::body::content_length_limit(MAX_BODY_BYTES))
            .and(warp::body::bytes())
            .and_then(move |content_type: Option<String>, body: Bytes| {
                let backend = Arc::clone(&backend);
                async move {
                    if let Err(error) = require_json_content_type(content_type.as_ref()) {
                        return Ok::<_, Rejection>(error.into_response());
                    }
                    let request = match serde_json::from_slice::<SelectServerRequest>(&body) {
                        Ok(request) => request,
                        Err(error) => {
                            return Ok::<_, Rejection>(
                                ApiError::invalid_request(format!("请求体不是合法的 JSON：{error}")).into_response(),
                            );
                        }
                    };
                    let payload = SelectServerResponse {
                        group: request.group.clone(),
                        node: request.node.clone(),
                    };
                    let response = match backend.select_server(request).await {
                        Ok(()) => json_response(StatusCode::OK, &payload),
                        Err(error) => error.into_response(),
                    };
                    Ok::<_, Rejection>(response)
                }
            })
    };

    list_subscriptions
        .or(add_subscription)
        .unify()
        .or(delete_subscription)
        .unify()
        .or(refresh_subscription)
        .unify()
        .or(list_servers)
        .unify()
        .or(refresh_servers)
        .unify()
        .or(select_server)
        .unify()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauri_plugin_mihomo::models::{DelayHistory, Proxy, ProxyType};
    use warp::test;

    struct StubBackend {
        subscriptions: Vec<SubscriptionSummary>,
        groups: Vec<ServerGroup>,
        failure: Option<ApiError>,
    }

    impl StubBackend {
        fn responding() -> Self {
            Self {
                subscriptions: vec![stub_subscription("R1", "订阅 A", true)],
                groups: vec![stub_group("🚀 节点选择", "香港 01", &["香港 01", "香港 02"])],
                failure: None,
            }
        }

        fn failing(error: ApiError) -> Self {
            Self {
                subscriptions: Vec::new(),
                groups: Vec::new(),
                failure: Some(error),
            }
        }

        fn respond<T>(&self, value: T) -> Result<T, ApiError> {
            match self.failure.clone() {
                Some(error) => Err(error),
                None => Ok(value),
            }
        }
    }

    #[async_trait]
    impl ApiBackend for StubBackend {
        async fn list_subscriptions(&self) -> Result<Vec<SubscriptionSummary>, ApiError> {
            std::future::ready(self.respond(self.subscriptions.clone())).await
        }

        async fn add_subscription(&self, request: AddSubscriptionRequest) -> Result<SubscriptionRef, ApiError> {
            let reference = std::future::ready(self.respond(SubscriptionRef {
                uid: "R-new".to_owned(),
                name: None,
            }))
            .await?;
            Ok(SubscriptionRef {
                name: request.name,
                ..reference
            })
        }

        async fn delete_subscription(&self, uid: &str) -> Result<SubscriptionRef, ApiError> {
            std::future::ready(self.respond(SubscriptionRef {
                uid: uid.to_owned(),
                name: None,
            }))
            .await
        }

        async fn refresh_subscription(&self, uid: &str) -> Result<SubscriptionRef, ApiError> {
            std::future::ready(self.respond(SubscriptionRef {
                uid: uid.to_owned(),
                name: None,
            }))
            .await
        }

        async fn list_servers(&self) -> Result<Vec<ServerGroup>, ApiError> {
            std::future::ready(self.respond(self.groups.clone())).await
        }

        async fn refresh_servers(&self) -> Result<Vec<ServerGroup>, ApiError> {
            std::future::ready(self.respond(self.groups.clone())).await
        }

        async fn select_server(&self, _request: SelectServerRequest) -> Result<(), ApiError> {
            std::future::ready(self.respond(())).await
        }
    }

    fn stub_subscription(uid: &str, name: &str, current: bool) -> SubscriptionSummary {
        SubscriptionSummary {
            uid: uid.to_owned(),
            name: Some(name.to_owned()),
            kind: Some("remote".to_owned()),
            url: Some("https://example.com/sub".to_owned()),
            updated: Some(1_700_000_000),
            current,
            extra: None,
        }
    }

    fn stub_group(name: &str, now: &str, members: &[&str]) -> ServerGroup {
        ServerGroup {
            name: name.to_owned(),
            kind: "Selector".to_owned(),
            now: Some(now.to_owned()),
            members: members
                .iter()
                .map(|member| ServerMember {
                    name: (*member).to_owned(),
                    kind: "Shadowsocks".to_owned(),
                    alive: true,
                    delay: Some(120),
                })
                .collect(),
        }
    }

    fn stub_backend() -> Arc<dyn ApiBackend> {
        Arc::new(StubBackend::responding())
    }

    fn failing_backend(error: ApiError) -> Arc<dyn ApiBackend> {
        Arc::new(StubBackend::failing(error))
    }

    async fn request_response(method: &str, path: &str, backend: &Arc<dyn ApiBackend>) -> Option<Response<String>> {
        test::request()
            .method(method)
            .path(path)
            .filter(&routes(Arc::clone(backend)))
            .await
            .ok()
    }

    fn json_body(body: &str) -> serde_json::Value {
        serde_json::from_str(body).unwrap_or(serde_json::Value::Null)
    }

    #[test]
    fn server_groups_skip_global_and_sort_by_name() {
        let mut proxies = Proxies::default();

        let node = Proxy {
            proxy_type: ProxyType::Shadowsocks,
            alive: true,
            history: vec![DelayHistory {
                time: "now".to_owned(),
                delay: 120,
            }],
            ..Default::default()
        };
        proxies.proxies.insert("香港 02".to_owned(), node);

        let other = Proxy {
            proxy_type: ProxyType::Vmess,
            ..Default::default()
        };
        proxies.proxies.insert("香港 01".to_owned(), other);

        let group = Proxy {
            proxy_type: ProxyType::Selector,
            now: Some("香港 02".to_owned()),
            all: Some(vec!["香港 02".to_owned(), "香港 01".to_owned()]),
            ..Default::default()
        };
        proxies.proxies.insert("🚀 节点选择".to_owned(), group);

        let global = Proxy {
            proxy_type: ProxyType::Selector,
            all: Some(vec!["🚀 节点选择".to_owned()]),
            ..Default::default()
        };
        proxies.proxies.insert("GLOBAL".to_owned(), global);

        let groups = server_groups(&proxies);

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "🚀 节点选择");
        assert_eq!(groups[0].kind, "Selector");
        assert_eq!(groups[0].now.as_deref(), Some("香港 02"));
        assert_eq!(groups[0].members.len(), 2);
        assert_eq!(groups[0].members[0].name, "香港 02");
        assert!(groups[0].members[0].alive);
        assert_eq!(groups[0].members[0].delay, Some(120));
        assert_eq!(groups[0].members[1].delay, None);
    }

    #[test]
    fn subscription_summary_marks_the_active_profile() {
        assert!(subscription_summary(&PrfItem::default(), None).is_none());

        let item = PrfItem {
            uid: Some("R1".into()),
            itype: Some("remote".into()),
            name: Some("订阅 A".into()),
            updated: Some(1_700_000_000),
            ..Default::default()
        };

        let summary = subscription_summary(&item, Some("R1"));
        assert_eq!(summary.as_ref().map(|summary| summary.uid.as_str()), Some("R1"));
        assert_eq!(
            summary.as_ref().and_then(|summary| summary.name.as_deref()),
            Some("订阅 A")
        );
        assert_eq!(
            summary.as_ref().and_then(|summary| summary.kind.as_deref()),
            Some("remote")
        );
        assert_eq!(
            summary.as_ref().and_then(|summary| summary.updated),
            Some(1_700_000_000)
        );
        assert_eq!(summary.as_ref().map(|summary| summary.current), Some(true));
    }

    #[tokio::test]
    async fn list_subscriptions_serves_summaries() {
        let response = request_response("GET", "/api/subscriptions", &stub_backend())
            .await
            .unwrap_or_default();

        assert_eq!(response.status(), StatusCode::OK);
        let value = json_body(&response.into_body());
        assert_eq!(value["subscriptions"][0]["uid"], "R1");
        assert_eq!(value["subscriptions"][0]["name"], "订阅 A");
        assert_eq!(value["subscriptions"][0]["current"], true);
    }

    #[tokio::test]
    async fn add_subscription_creates_and_returns_the_reference() {
        let response = test::request()
            .method("POST")
            .path("/api/subscriptions")
            .json(&serde_json::json!({ "url": "https://example.com/sub", "name": "订阅 B" }))
            .filter(&routes(stub_backend()))
            .await
            .unwrap_or_default();

        assert_eq!(response.status(), StatusCode::CREATED);
        let value = json_body(&response.into_body());
        assert_eq!(value["uid"], "R-new");
        assert_eq!(value["name"], "订阅 B");
    }

    #[tokio::test]
    async fn add_subscription_rejects_a_non_json_content_type() {
        let response = test::request()
            .method("POST")
            .path("/api/subscriptions")
            .body("{\"url\": \"https://example.com/sub\"}")
            .filter(&routes(stub_backend()))
            .await
            .unwrap_or_default();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(json_body(&response.into_body())["code"], "INVALID_REQUEST");
    }

    #[tokio::test]
    async fn add_subscription_rejects_a_malformed_body() {
        let response = test::request()
            .method("POST")
            .path("/api/subscriptions")
            .json(&serde_json::json!(["not", "an", "object"]))
            .filter(&routes(stub_backend()))
            .await
            .unwrap_or_default();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(json_body(&response.into_body())["code"], "INVALID_REQUEST");
    }

    #[tokio::test]
    async fn delete_and_refresh_return_the_subscription_reference() {
        let response = request_response("DELETE", "/api/subscriptions/R1", &stub_backend())
            .await
            .unwrap_or_default();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(&response.into_body())["uid"], "R1");

        let response = test::request()
            .method("POST")
            .path("/api/subscriptions/R1/refresh")
            .header("content-type", "application/json")
            .filter(&routes(stub_backend()))
            .await
            .unwrap_or_default();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(&response.into_body())["uid"], "R1");
    }

    #[tokio::test]
    async fn refresh_without_a_content_type_is_rejected() {
        let response = test::request()
            .method("POST")
            .path("/api/subscriptions/R1/refresh")
            .filter(&routes(stub_backend()))
            .await
            .unwrap_or_default();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(json_body(&response.into_body())["code"], "INVALID_REQUEST");
    }

    #[tokio::test]
    async fn list_and_refresh_servers_serve_groups() {
        for (method, path) in [("GET", "/api/servers"), ("POST", "/api/servers/refresh")] {
            let response = test::request()
                .method(method)
                .path(path)
                .header("content-type", "application/json")
                .filter(&routes(stub_backend()))
                .await
                .unwrap_or_default();
            assert_eq!(response.status(), StatusCode::OK, "{method} {path}");
            let value = json_body(&response.into_body());
            assert_eq!(value["groups"][0]["name"], "🚀 节点选择");
            assert_eq!(value["groups"][0]["now"], "香港 01");
        }
    }

    #[tokio::test]
    async fn select_server_rejects_unknown_groups() {
        let mut proxies = Proxies::default();
        let group = Proxy {
            all: Some(vec!["香港 01".to_owned()]),
            ..Default::default()
        };
        proxies.proxies.insert("🚀 节点选择".to_owned(), group);

        assert!(group_contains_server(&proxies, "🚀 节点选择", "香港 01"));
        assert!(!group_contains_server(&proxies, "🚀 节点选择", "不存在的节点"));
        assert!(!group_contains_server(&proxies, "不存在的组", "香港 01"));

        let response = test::request()
            .method("POST")
            .path("/api/servers/select")
            .json(&serde_json::json!({ "group": "🚀 节点选择", "node": "香港 01" }))
            .filter(&routes(stub_backend()))
            .await
            .unwrap_or_default();

        assert_eq!(response.status(), StatusCode::OK);
        let value = json_body(&response.into_body());
        assert_eq!(value["group"], "🚀 节点选择");
        assert_eq!(value["node"], "香港 01");
    }

    #[tokio::test]
    async fn backend_errors_map_to_the_json_error_body() {
        let backend = failing_backend(ApiError::not_found("订阅不存在：R9"));
        let response = request_response("GET", "/api/subscriptions", &backend)
            .await
            .unwrap_or_default();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let value = json_body(&response.into_body());
        assert_eq!(value["code"], "NOT_FOUND");
        assert_eq!(value["message"], "订阅不存在：R9");

        let backend = failing_backend(ApiError::unavailable("内核未运行"));
        let response = request_response("GET", "/api/servers", &backend)
            .await
            .unwrap_or_default();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(json_body(&response.into_body())["code"], "NOT_READY");
    }

    #[test]
    fn update_failures_classify_by_the_persist_marker() {
        let failure = cmd::CommandFailure::coded(
            "PROFILE_UPDATE_FAILED",
            "订阅已保存，但未能确认已应用到内核: connection refused",
        );
        assert!(matches!(
            update_failure(failure),
            ApiError {
                code: "INTERNAL_ERROR",
                ..
            }
        ));

        let failure = cmd::CommandFailure::coded("PROFILE_UPDATE_FAILED", "failed to fetch remote profile");
        assert!(matches!(
            update_failure(failure),
            ApiError {
                code: "UPSTREAM_FAILED",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn unknown_api_paths_do_not_match() {
        assert!(request_response("GET", "/api/unknown", &stub_backend()).await.is_none());
    }

    #[tokio::test]
    async fn api_routes_answer_after_the_commands_branch_rejects() {
        // Mirrors the composition in utils::server, where the single-instance
        // routes and the API routes share one filter chain.
        let commands = warp::path!("commands" / "visible")
            .and(warp::get())
            .and_then(|| async { Ok::<_, Rejection>(json_response(StatusCode::OK, &"ok")) });
        let combined = commands.or(routes(stub_backend())).unify();

        let visible = test::request()
            .method("GET")
            .path("/commands/visible")
            .filter(&combined)
            .await;
        assert_eq!(visible.unwrap_or_default().into_body(), "\"ok\"");

        let servers = test::request()
            .method("GET")
            .path("/api/servers")
            .filter(&combined)
            .await;
        let response = servers.unwrap_or_default();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(&response.into_body())["groups"][0]["name"], "🚀 节点选择");
    }
}
