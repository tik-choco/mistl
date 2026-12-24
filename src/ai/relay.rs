//! tc-ai-api routing and local lifecycle aggregation.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures_util::future::join_all;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};

use super::api_server::RelayRequest;
use super::endpoints;
use super::oai_tunnel::{self, TunnelResponse};
use super::{AiRoom, AiService, DISCOVERY_TIMEOUT, ProtocolMessage, protocol};
use crate::config::AiProviderConfig;

const JOB_LIMIT: usize = 1024;
const JOB_TTL: Duration = Duration::from_secs(25 * 60 * 60);

pub(super) struct Jobs<T>(Mutex<HashMap<String, (T, Instant)>>);

impl<T> Default for Jobs<T> {
    fn default() -> Self {
        Self(Mutex::new(HashMap::new()))
    }
}

impl<T: Clone> Jobs<T> {
    fn snapshot(&self) -> HashMap<String, T> {
        self.snapshot_at(Instant::now())
    }

    fn snapshot_at(&self, now: Instant) -> HashMap<String, T> {
        let mut jobs = self.0.lock().expect("relay jobs lock");
        jobs.retain(|_, (_, at)| now.saturating_duration_since(*at) < JOB_TTL);
        jobs.iter()
            .map(|(id, (route, _))| (id.clone(), route.clone()))
            .collect()
    }

    fn remember(&self, response: &TunnelResponse, route: T) {
        self.remember_family("/3d/generations", response, route);
    }

    fn remember_family(&self, family: &str, response: &TunnelResponse, route: T) {
        // Media job families also accept 201 Created; 3D keeps 200/202.
        let created = matches!(response.status, 200 | 202)
            || family != "/3d/generations" && response.status == 201;
        if !created {
            return;
        }
        let Ok(body) = serde_json::from_slice::<Value>(&response.body) else {
            return;
        };
        let Some(key) = body
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| oai_tunnel::binding_key(family, id))
        else {
            return;
        };
        let mut jobs = self.0.lock().expect("relay jobs lock");
        jobs.retain(|_, (_, at)| at.elapsed() < JOB_TTL);
        if jobs.len() >= JOB_LIMIT
            && !jobs.contains_key(&key)
            && let Some(oldest) = jobs
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(id, _)| id.clone())
        {
            jobs.remove(&oldest);
        }
        jobs.insert(key, (route, Instant::now()));
    }

    fn forget(&self, key: &str) {
        self.0.lock().expect("relay jobs lock").remove(key);
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum Route {
    Http { provider_id: String },
    Room { room: String },
}

fn json_response(status: u16, body: Value) -> TunnelResponse {
    TunnelResponse {
        status,
        content_type: "application/json".into(),
        body: serde_json::to_vec(&body).expect("JSON response"),
    }
}

fn error(status: u16, message: &str, code: &str, param: Option<&str>) -> TunnelResponse {
    let mut body = json!({"error":{"message":message,"type":"invalid_request_error","code":code}});
    if let Some(param) = param {
        body["error"]["param"] = json!(param);
    }
    json_response(status, body)
}

fn not_found() -> TunnelResponse {
    error(404, "generation not found", "not_found", Some("id"))
}

fn valid_id(id: &str) -> bool {
    id.len() == 38
        && id.starts_with("gen3d_")
        && id.as_bytes()[6..]
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}

fn job_id(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/3d/generations/")?;
    let id = rest.strip_suffix("/content").unwrap_or(rest);
    valid_id(id).then_some(id)
}

fn job_key(path: &str) -> Option<&str> {
    job_id(path).or_else(|| oai_tunnel::media_job_key(path).map(|(key, _)| key))
}

fn list_family(path: &str) -> bool {
    path == "/3d/generations"
        || oai_tunnel::media_kind(path).is_some_and(|(prefix, _)| path == prefix)
}

fn path_not_found(path: &str) -> TunnelResponse {
    if oai_tunnel::media_kind(path).is_some() {
        oai_tunnel::media_job_not_found()
    } else {
        not_found()
    }
}

fn allowed(method: &str, path: &str) -> bool {
    endpoints::lookup(path).is_some_and(|e| e.relay && e.allows(method, path))
}

/// Parses a model-routed passthrough body; `Err` is the 400 to return.
/// There is no built-in default model: routing needs an explicit id.
fn generation_body(request: &RelayRequest) -> std::result::Result<Value, TunnelResponse> {
    let body: Value = serde_json::from_slice(request.body.as_deref().unwrap_or_default())
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| error(400, "body must be a JSON object", "invalid_request", None))?;
    match body.get("model") {
        Some(Value::String(model)) if !model.trim().is_empty() => Ok(body),
        None | Some(Value::Null) | Some(Value::String(_)) => Err(oai_tunnel::missing_model()),
        _ => Err(error(
            400,
            "model must be a string",
            "invalid_request",
            Some("model"),
        )),
    }
}

fn multipart_error(message: &str) -> TunnelResponse {
    if message == "request_too_large" {
        error(
            413,
            "request body too large for relay",
            "request_too_large",
            None,
        )
    } else {
        error(400, message, "invalid_request", None)
    }
}

fn relay_form(
    request: &RelayRequest,
    path: &str,
) -> std::result::Result<Option<super::multipart::Form>, TunnelResponse> {
    let kind = endpoints::lookup(path)
        .expect("relay endpoint")
        .post_body(path);
    let Some(content_type) = request.multipart.as_deref() else {
        return if kind.multipart_only() {
            Err(error(
                415,
                "Content-Type must be multipart/form-data",
                "invalid_request",
                None,
            ))
        } else {
            Ok(None)
        };
    };
    let body = request.body.as_deref().unwrap_or_default();
    if request.method != "POST" || !kind.raw_multipart() {
        return Err(error(
            415,
            "multipart not supported for this route",
            "invalid_request",
            None,
        ));
    }
    if body.len() > kind.cap(true) {
        return Err(multipart_error("request_too_large"));
    }
    super::multipart::Form::parse(body, content_type)
        .map(Some)
        .map_err(multipart_error)
}

fn form_body(
    form: &super::multipart::Form,
    request: &RelayRequest,
) -> std::result::Result<Value, TunnelResponse> {
    let model = form
        .model(request.body.as_deref().unwrap_or_default())
        .ok_or_else(oai_tunnel::missing_model)?;
    Ok(json!({"model": model}))
}

fn relativize(mut response: TunnelResponse) -> TunnelResponse {
    if response.content_type.to_ascii_lowercase().contains("json")
        && let Ok(mut body) = serde_json::from_slice::<Value>(&response.body)
    {
        oai_tunnel::relativize_job_urls(&mut body);
        response.body = serde_json::to_vec(&body).expect("JSON response");
    }
    response
}

fn merge_lists(family: &str, responses: Vec<TunnelResponse>) -> TunnelResponse {
    let generation = family == "/3d/generations";
    let mut seen = HashSet::new();
    let mut data = Vec::new();
    for response in responses
        .into_iter()
        .filter(|r| (200..300).contains(&r.status))
    {
        if let Ok(mut body) = serde_json::from_slice::<Value>(&response.body)
            && let Some(jobs) = body.get_mut("data").and_then(Value::as_array_mut)
        {
            for job in jobs.drain(..) {
                if let Some(id) = job.get("id").and_then(Value::as_str).filter(|id| {
                    if generation {
                        valid_id(id)
                    } else {
                        oai_tunnel::valid_media_id(id)
                    }
                }) && seen.insert(id.to_string())
                {
                    data.push(job);
                }
            }
        }
    }
    data.sort_by_key(|job| {
        std::cmp::Reverse(if generation {
            job.get("created")
                .and_then(Value::as_i64)
                .unwrap_or_default()
        } else {
            oai_tunnel::job_created(job, false).min(i64::MAX as u64) as i64
        })
    });
    let response = json_response(200, json!({"object":"list","data":data}));
    if generation {
        relativize(response)
    } else {
        response
    }
}

// Unlike the 3D path, media lists may include large job metadata from many
// routes. Bound the fan-out and retained responses, including room replies.
async fn list_replies(
    family: &str,
    requests: impl Iterator<Item = impl std::future::Future<Output = Result<TunnelResponse>>>,
) -> Result<Vec<TunnelResponse>> {
    if family == "/3d/generations" {
        return Ok(join_all(requests)
            .await
            .into_iter()
            .filter_map(Result::ok)
            .collect());
    }
    let mut replies = Box::pin(stream::iter(requests).buffered(4));
    let mut responses = Vec::new();
    let mut bytes = 0usize;
    while let Some(response) = replies.next().await {
        if let Ok(response) = response
            && (200..300).contains(&response.status)
        {
            bytes = bytes.saturating_add(response.body.len());
            anyhow::ensure!(bytes <= oai_tunnel::MAX_BYTES, "media job list too large");
            responses.push(response);
        }
    }
    Ok(responses)
}

impl AiService {
    fn generation_route(&self, model: Option<&str>) -> Result<(Route, String)> {
        let config = self.state.routable_config();
        let reference = self.resolve(&config.ai, model)?;
        let resolved = crate::config::resolve_ref(&config.ai, Some(&reference))
            .context("ai: model reference unavailable")?;
        let route = match resolved.base_url.strip_prefix("mist-network://") {
            Some(room) => Route::Room {
                room: room.to_string(),
            },
            None => Route::Http {
                provider_id: reference.provider_id,
            },
        };
        Ok((route, resolved.model))
    }

    async fn forward_route(
        self: Arc<Self>,
        route: Route,
        request: RelayRequest,
    ) -> Result<TunnelResponse> {
        match route {
            Route::Room { room } => {
                let routes = self
                    .api_room(room)
                    .await?
                    .context("ai: room is not enabled")?;
                if request.path == "/chat/completions" {
                    let body = serde_json::from_slice(request.body.as_deref().unwrap_or_default())?;
                    return (routes.oai)(body).await;
                }
                (routes.relay)(request).await
            }
            Route::Http { provider_id } => {
                let config = self.state.routable_config();
                let provider = config
                    .ai
                    .providers
                    .iter()
                    .find(|p| {
                        p.id == provider_id
                            && p.enabled
                            && !p.base_url.starts_with("mist-network://")
                    })
                    .context("ai: provider unavailable")?;
                let (path, range) = oai_tunnel::split_range(&request.path)?;
                let image = request.method == "POST" && oai_tunnel::image_post(&path);
                // Only the 3D deadline depends on the request body.
                let body = request
                    .body
                    .as_deref()
                    .filter(|_| path == "/3d/generations")
                    .and_then(|raw| serde_json::from_slice::<Value>(raw).ok())
                    .unwrap_or(Value::Null);
                let deadline = oai_tunnel::relay_deadline(&request.method, &path, &body);
                let cap = if image {
                    oai_tunnel::MAX_IMAGE_RESPONSE_BYTES
                } else {
                    oai_tunnel::MAX_BYTES
                };
                let response = if let Some(content_type) = request.multipart {
                    oai_tunnel::forward_multipart(
                        &provider.base_url,
                        &provider.api_key,
                        &path,
                        request.body.unwrap_or_default(),
                        &content_type,
                        deadline,
                        cap,
                    )
                    .await?
                } else {
                    oai_tunnel::forward_capped(
                        &provider.base_url,
                        &provider.api_key,
                        &request.method,
                        &path,
                        request.body,
                        range,
                        deadline,
                        cap,
                    )
                    .await?
                };
                Ok(if path.starts_with("/3d/generations") {
                    relativize(response)
                } else {
                    response
                })
            }
        }
    }

    pub(super) async fn relay_request(
        self: Arc<Self>,
        mut request: RelayRequest,
    ) -> Result<TunnelResponse> {
        if oai_tunnel::media_kind(&request.path).is_some()
            && !allowed(&request.method, &request.path)
        {
            return Ok(path_not_found(&request.path));
        }
        let (path, _) = match oai_tunnel::split_range(&request.path) {
            Ok(parts) => parts,
            Err(err) => return Ok(error(400, &err.to_string(), "invalid_request", None)),
        };
        if !allowed(&request.method, &path) {
            return Ok(path_not_found(&path));
        }
        if matches!(path.as_str(), "/health" | "/api/ps") {
            return lifecycle(&self.state.routable_config().ai.providers, &request).await;
        }
        if path == "/audio/voices" {
            let config = self.state.routable_config();
            let Some(resolved) = crate::config::resolve_voice(&config.ai, config.ai.tts.as_ref())
            else {
                return Ok(error(404, "No TTS provider configured", "not_found", None));
            };
            if let Some(room) = resolved.base_url.strip_prefix("mist-network://") {
                return self
                    .forward_route(
                        Route::Room {
                            room: room.to_string(),
                        },
                        request,
                    )
                    .await;
            }
            let response = oai_tunnel::forward_with(
                &resolved.base_url,
                &resolved.api_key,
                "GET",
                "/audio/voices",
                None,
                None,
                super::VOICE_CATALOG_TIMEOUT,
            )
            .await;
            if let Ok(response) = response
                && (200..300).contains(&response.status)
            {
                return Ok(response);
            }
            return oai_tunnel::forward_with(
                &resolved.base_url,
                &resolved.api_key,
                "GET",
                "/voices",
                None,
                None,
                super::VOICE_CATALOG_TIMEOUT,
            )
            .await;
        }
        if oai_tunnel::is_motion_catalog(&path) {
            let model = match oai_tunnel::motion_catalog_model(&path) {
                Ok(model) => model,
                Err(response) => return Ok(response),
            };
            let (route, model) = self.generation_route(Some(&model))?;
            request.path = oai_tunnel::motion_catalog_path(&path, &model)?;
            return self.forward_route(route, request).await;
        }
        if request.method == "POST" {
            let form = match relay_form(&request, &path) {
                Ok(form) => form,
                Err(response) => return Ok(response),
            };
            let body = if let Some(ref form) = form {
                match form_body(form, &request) {
                    Ok(body) => body,
                    Err(response) => return Ok(response),
                }
            } else if path == "/chat/completions" {
                // The local API has already validated the image request.
                serde_json::from_slice(request.body.as_deref().unwrap_or_default())?
            } else {
                match generation_body(&request) {
                    Ok(body) => body,
                    Err(response) => return Ok(response),
                }
            };
            let (route, model) = self.generation_route(body["model"].as_str())?;
            if let Some(form) = form {
                let cap = endpoints::lookup(&path)
                    .expect("relay endpoint")
                    .post_body(&path)
                    .cap(true);
                let cap = if matches!(route, Route::Room { .. }) {
                    cap.min(oai_tunnel::MAX_BYTES)
                } else {
                    cap
                };
                request.body = match form.rewrite_model(
                    request.body.take().unwrap_or_default(),
                    &model,
                    cap,
                ) {
                    Ok(body) => Some(body),
                    Err(message) => return Ok(multipart_error(message)),
                };
            } else {
                let mut set = vec![("model", json!(model))];
                if path == "/chat/completions" && body.get("stream").is_some() {
                    set.push(("stream", json!(false)));
                }
                request.body = Some(oai_tunnel::rewrite_object(
                    request.body.as_deref().unwrap_or_default(),
                    &set,
                    &[],
                )?);
            }
            let response = self.clone().forward_route(route.clone(), request).await?;
            if path == "/3d/generations" {
                self.relay_jobs.remember(&response, route);
            } else if list_family(&path) {
                self.relay_jobs.remember_family(&path, &response, route);
            }
            return Ok(response);
        }
        let jobs = self.relay_jobs.snapshot();
        if list_family(&path) {
            let mut routes: HashSet<_> = jobs
                .into_iter()
                .filter(|(key, _)| oai_tunnel::binding_in_family(&path, key))
                .map(|(_, route)| route)
                .collect();
            {
                let rooms = self.rooms.read().expect("ai rooms lock");
                routes.extend(
                    rooms
                        .iter()
                        .filter(|(_, session)| {
                            session
                                .relay_jobs
                                .snapshot()
                                .keys()
                                .any(|key| oai_tunnel::binding_in_family(&path, key))
                        })
                        .map(|(room, _)| Route::Room { room: room.clone() }),
                );
            }
            let mut routes: Vec<_> = routes.into_iter().collect();
            // Stable order also makes duplicate ids resolve consistently.
            routes.sort_by_key(|route| format!("{route:?}"));
            let replies = list_replies(
                &path,
                routes.into_iter().map(|route| {
                    self.clone().forward_route(
                        route,
                        RelayRequest {
                            method: "GET".into(),
                            path: path.clone(),
                            body: None,
                            multipart: None,
                        },
                    )
                }),
            )
            .await?;
            return Ok(merge_lists(&path, replies));
        }
        let id = job_key(&path).expect("validated job path");
        // Jobs this daemon did not create (or forgot on restart) are unknown.
        let route = jobs.get(id).cloned().or_else(|| {
            let rooms = self.rooms.read().expect("ai rooms lock");
            rooms.iter().find_map(|(room, session)| {
                session
                    .relay_jobs
                    .snapshot()
                    .contains_key(id)
                    .then(|| Route::Room { room: room.clone() })
            })
        });
        let Some(route) = route else {
            return Ok(path_not_found(&path));
        };
        let delete = request.method == "DELETE";
        let response = self.clone().forward_route(route, request).await?;
        if oai_tunnel::media_kind(&path).is_some()
            && (response.status == 404 || delete && (200..300).contains(&response.status))
        {
            self.relay_jobs.forget(id);
        }
        Ok(response)
    }
}

impl AiRoom {
    // Called only after Consumer accepts the advertisement, preserving its
    // transport identity, trust policy and catalog bounds.
    pub(super) fn record_relay_voices(&self, from: &str, msg: &ProtocolMessage) {
        if let ProtocolMessage::ProviderHello {
            services, voices, ..
        } = msg
        {
            let mut catalog = self.relay_voices.write().expect("relay voices lock");
            if protocol::advertises_service(services, protocol::SERVICE_TTS) {
                if catalog.len() < 256 || catalog.contains_key(from) {
                    catalog.insert(from.to_string(), voices.clone().unwrap_or_default());
                }
            } else {
                catalog.remove(from);
            }
        }
    }

    pub(super) async fn relay(self: Arc<Self>, request: RelayRequest) -> Result<TunnelResponse> {
        if oai_tunnel::media_kind(&request.path).is_some()
            && !allowed(&request.method, &request.path)
        {
            return Ok(path_not_found(&request.path));
        }
        let (path, _) = match oai_tunnel::split_range(&request.path) {
            Ok(parts) => parts,
            Err(err) => return Ok(error(400, &err.to_string(), "invalid_request", None)),
        };
        if !allowed(&request.method, &path)
            || matches!(path.as_str(), "/health" | "/api/ps" | "/chat/completions")
        {
            return Ok(path_not_found(&path));
        }
        if path == "/audio/voices" {
            self.broadcast(ProtocolMessage::ConsumerHello).await;
            let Ok(info) = self
                .consumer
                .wait_for_service(protocol::SERVICE_TTS, DISCOVERY_TIMEOUT)
                .await
            else {
                return Ok(error(404, "No TTS provider found", "not_found", None));
            };
            let mut voices: BTreeSet<String> = self
                .relay_voices
                .read()
                .expect("relay voices lock")
                .values()
                .flatten()
                .cloned()
                .collect();
            voices.extend(info.voices.unwrap_or_default());
            let data: Vec<_> = voices
                .into_iter()
                .map(|v| json!({"id":v,"name":v,"object":"voice"}))
                .collect();
            return Ok(json_response(
                200,
                json!({"object":"list","count":data.len(),"data":data,"voices":data}),
            ));
        }
        let catalog = oai_tunnel::is_motion_catalog(&path);
        if request.method == "POST" || catalog {
            let form = match relay_form(&request, &path) {
                Ok(form) => form,
                Err(response) => return Ok(response),
            };
            let (body, model) = if catalog {
                let model = match oai_tunnel::motion_catalog_model(&path) {
                    Ok(model) => model,
                    Err(response) => return Ok(response),
                };
                (Value::Null, model)
            } else {
                let parsed = if let Some(ref form) = form {
                    form_body(form, &request)
                } else {
                    generation_body(&request)
                };
                let body = match parsed {
                    Ok(body) => body,
                    Err(response) => return Ok(response),
                };
                let model = body["model"].as_str().expect("validated model").to_string();
                (body, model)
            };
            let kind = endpoints::lookup(&path)
                .expect("relay endpoint")
                .post_body(&path);
            let info = if form.is_some() {
                self.broadcast(ProtocolMessage::ConsumerHello).await;
                match self
                    .consumer
                    .wait_for_multipart_model(&model, kind.legacy_multipart(), DISCOVERY_TIMEOUT)
                    .await
                {
                    Ok(info) => info,
                    Err(err) if err.is::<super::ModelNotFound>() => return Err(err),
                    Err(_) => {
                        return Ok(error(
                            404,
                            "No provider supports this multipart request for the requested model.",
                            "unsupported_service",
                            Some("model"),
                        ));
                    }
                }
            } else {
                self.consumer
                    .validate_api_model(protocol::SERVICE_OAI, Some(&model))?;
                self.broadcast(ProtocolMessage::ConsumerHello).await;
                self.consumer
                    .wait_for_service_model(protocol::SERVICE_OAI, Some(&model), DISCOVERY_TIMEOUT)
                    .await?
            };
            let raw = request.body.as_deref().unwrap_or_default();
            let legacy_json = if let Some(form) = form {
                if raw.len() > oai_tunnel::MAX_BYTES {
                    return Ok(multipart_error("request_too_large"));
                }
                if !protocol::advertises_service(&info.services, protocol::SERVICE_OAI_MULTIPART) {
                    let converted = match super::api_server::legacy_multipart_json(
                        &path,
                        raw,
                        &form.boundary,
                    ) {
                        Ok(body) => body,
                        Err(message) => return Ok(multipart_error(message)),
                    };
                    if converted.len() > oai_tunnel::MAX_BYTES {
                        return Ok(multipart_error("request_too_large"));
                    }
                    // The legacy adapter must retain the model used for routing.
                    if serde_json::from_slice::<Value>(&converted)
                        .ok()
                        .and_then(|v| v["model"].as_str().map(str::to_string))
                        .as_deref()
                        != Some(model.as_str())
                    {
                        return Ok(multipart_error("invalid multipart model"));
                    }
                    Some(converted)
                } else {
                    None
                }
            } else {
                None
            };
            let (raw, content_type) = match legacy_json.as_deref() {
                Some(json) => (json, "application/json"),
                None => (
                    raw,
                    request.multipart.as_deref().unwrap_or("application/json"),
                ),
            };
            let response = self
                .oai
                .request_method_with_content_type(
                    &info.node_id,
                    &request.method,
                    &path,
                    raw,
                    content_type,
                    oai_tunnel::relay_deadline(&request.method, &path, &body),
                )
                .await?;
            if path == "/3d/generations" {
                self.relay_jobs.remember(&response, info.node_id);
            } else if list_family(&path) {
                self.relay_jobs
                    .remember_family(&path, &response, info.node_id);
            }
            return Ok(response);
        }
        let jobs = self.relay_jobs.snapshot();
        if list_family(&path) {
            let peers: BTreeSet<_> = jobs
                .into_iter()
                .filter(|(key, _)| oai_tunnel::binding_in_family(&path, key))
                .map(|(_, peer)| peer)
                .collect();
            let responses = list_replies(
                &path,
                peers.into_iter().map(|peer| {
                    let oai = self.oai.clone();
                    let path = path.clone();
                    async move {
                        oai.request_method(
                            &peer,
                            "GET",
                            &path,
                            &[],
                            oai_tunnel::relay_deadline("GET", &path, &Value::Null),
                        )
                        .await
                    }
                }),
            )
            .await?;
            return Ok(merge_lists(&path, responses));
        }
        let key = job_key(&path).expect("validated job path");
        let Some(peer) = jobs.get(key) else {
            return Ok(path_not_found(&path));
        };
        let response = self
            .oai
            .request_method(
                peer,
                &request.method,
                &request.path,
                &[],
                oai_tunnel::relay_deadline(&request.method, &path, &Value::Null),
            )
            .await?;
        if oai_tunnel::media_kind(&path).is_some()
            && (response.status == 404
                || request.method == "DELETE" && (200..300).contains(&response.status))
        {
            self.relay_jobs.forget(key);
        }
        Ok(response)
    }
}

fn origin(provider: &AiProviderConfig) -> &str {
    let base = provider.base_url.trim_end_matches('/');
    base.strip_suffix("/v1").unwrap_or(base)
}

/// `GET <origin><path>` on one provider's root (lifecycle routes live
/// outside `/v1`).
async fn lifecycle_get(
    provider: &AiProviderConfig,
    path: &str,
    timeout: u64,
) -> Result<TunnelResponse> {
    oai_tunnel::forward_with(
        origin(provider),
        &provider.api_key,
        "GET",
        path,
        None,
        None,
        Duration::from_secs(timeout),
    )
    .await
}

fn successful_json(response: Result<TunnelResponse>) -> Option<Value> {
    let response = response.ok()?;
    if !(200..300).contains(&response.status) {
        return None;
    }
    serde_json::from_slice(&response.body).ok()
}

async fn lifecycle(
    providers: &[AiProviderConfig],
    request: &RelayRequest,
) -> Result<TunnelResponse> {
    let providers: Vec<_> = providers
        .iter()
        .filter(|p| {
            p.enabled && (p.base_url.starts_with("http://") || p.base_url.starts_with("https://"))
        })
        .collect();
    if request.path == "/health" {
        let results = join_all(providers.iter().map(|p| lifecycle_get(p, "/health", 2))).await;
        let mut backends = serde_json::Map::new();
        for (provider, result) in providers.iter().zip(results) {
            backends.insert(
                provider.id.clone(),
                json!(if result.is_ok_and(|r| (200..300).contains(&r.status)) {
                    "ok"
                } else {
                    "unreachable"
                }),
            );
        }
        return Ok(json_response(
            200,
            json!({"status":"ok","backends":backends}),
        ));
    }
    let results = join_all(providers.iter().map(|p| lifecycle_get(p, "/api/ps", 3))).await;
    let mut models = Vec::new();
    for (provider, result) in providers.iter().zip(results) {
        let Some(entries) = successful_json(result)
            .and_then(|mut v| v.get_mut("models").map(Value::take))
            .and_then(|v| match v {
                Value::Array(entries) => Some(entries),
                _ => None,
            })
        else {
            continue;
        };
        for entry in entries {
            if let Value::Object(mut entry) = entry {
                let backend = entry
                    .get("backend")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|backend| format!("{}/{backend}", provider.id))
                    .unwrap_or_else(|| provider.id.clone());
                entry.insert("backend".into(), json!(backend));
                models.push(Value::Object(entry));
            }
        }
    }
    Ok(json_response(200, json!({"models":models})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VoiceConfig;
    use crate::daemon::AppState;
    use std::sync::RwLock;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const ID: &str = "gen3d_00000000000000000000000000000001";
    const OTHER: &str = "gen3d_00000000000000000000000000000002";

    struct Mock {
        provider: AiProviderConfig,
        requests: Arc<Mutex<Vec<(String, String, Value, String)>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Mock {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn mock(
        id: &str,
        handler: impl Fn(&str, &str, &Value) -> (u16, Value) + Send + Sync + 'static,
    ) -> Mock {
        mock_bytes(id, move |method, path, body| {
            let (status, response) = handler(method, path, body);
            (
                status,
                "application/json",
                serde_json::to_vec(&response).unwrap(),
            )
        })
        .await
    }

    async fn mock_bytes(
        id: &str,
        handler: impl Fn(&str, &str, &Value) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
    ) -> Mock {
        mock_raw(id, move |method, path, body| {
            let body = serde_json::from_slice(body).unwrap_or(Value::Null);
            handler(method, path, &body)
        })
        .await
    }

    async fn mock_raw(
        id: &str,
        handler: impl Fn(&str, &str, &[u8]) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
    ) -> Mock {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1/", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let task = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let headers_end = loop {
                    let mut buf = [0; 4096];
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0 && bytes.len() < 128 * 1024);
                    bytes.extend_from_slice(&buf[..n]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let headers = String::from_utf8(bytes[..headers_end].to_vec()).unwrap();
                let length: usize = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                while bytes.len() < headers_end + length {
                    let mut buf = [0; 4096];
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&buf[..n]);
                }
                let mut first = headers.lines().next().unwrap().split_whitespace();
                let method = first.next().unwrap().to_string();
                let path = first.next().unwrap().to_string();
                let body = &bytes[headers_end..headers_end + length];
                let (status, content_type, response) = handler(&method, &path, body);
                let parsed = serde_json::from_slice(body).unwrap_or(Value::Null);
                recorded
                    .lock()
                    .unwrap()
                    .push((method, path, parsed, headers));
                let body = response;
                let header = format!(
                    "HTTP/1.1 {status} Mock\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(header.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            }
        });
        Mock {
            provider: AiProviderConfig {
                id: id.into(),
                base_url,
                api_key: "mock-key".into(),
                models: vec!["3d-model".into()],
                ..Default::default()
            },
            requests,
            task,
        }
    }

    fn service(providers: Vec<AiProviderConfig>) -> Arc<AiService> {
        let state = AppState::for_test();
        let mut config = state.config();
        config.ai.providers = providers;
        state.set_config(config);
        Arc::new(AiService {
            state,
            rooms: RwLock::new(HashMap::new()),
            on_demand: Default::default(),
            sync: tokio::sync::Mutex::new(()),
            api_server: tokio::sync::Mutex::new(None),
            relay_jobs: Default::default(),
        })
    }

    fn request(method: &str, path: &str, body: Option<Value>) -> RelayRequest {
        RelayRequest {
            method: method.into(),
            path: path.into(),
            body: body.map(|v| serde_json::to_vec(&v).unwrap()),
            multipart: None,
        }
    }

    fn room(send: super::super::SendFn) -> Arc<AiRoom> {
        Arc::new(AiRoom {
            relay_jobs: Default::default(),
            relay_voices: Default::default(),
            cache_lock: Mutex::new(()),
            room: "test".into(),
            node_id: "node".into(),
            consumer: super::super::Consumer::new(send.clone()),
            voice: super::super::voice_consumer::VoiceConsumer::new(send.clone()),
            oai: oai_tunnel::TunnelConsumer::new(send.clone()),
            send,
            provider: RwLock::new(None),
            handlers: Arc::new(tokio::sync::Semaphore::new(64)),
            dropped_messages: Default::default(),
        })
    }

    fn value(response: TunnelResponse) -> Value {
        serde_json::from_slice(&response.body).unwrap()
    }

    async fn responses_server(service: Arc<AiService>) -> Arc<super::super::ApiServer> {
        use super::super::api_server;
        let raw_service = service.clone();
        let proxy: api_server::ChatProxyFn =
            Arc::new(move |raw| Box::pin(raw_service.clone().proxy_chat(raw)));
        let relay_service = service.clone();
        let relay: api_server::RelayFn =
            Arc::new(move |request| Box::pin(relay_service.clone().relay(request)));
        let rooms: api_server::RoomsFn =
            Arc::new(move |room| Box::pin(service.clone().api_room(room)));
        super::super::ApiServer::start_with_rooms(
            "127.0.0.1:0",
            Arc::new(|_, _, _, _| Box::pin(async { panic!("unexpected typed chat call") })),
            Arc::new(Vec::new),
            Arc::new(|_, _| Box::pin(async { panic!("unexpected TTS call") })),
            Arc::new(|_| Box::pin(async { panic!("unexpected STT call") })),
            None,
            Some(relay),
            Some(rooms),
            None,
            Some(proxy),
        )
        .await
        .unwrap()
    }

    fn responses_room() -> (
        Arc<AiService>,
        Arc<AiRoom>,
        tokio::sync::mpsc::UnboundedReceiver<(String, ProtocolMessage)>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let session = room(Arc::new(move |peer, message| {
            tx.send((peer.to_string(), message)).unwrap();
        }));
        let service = service(vec![AiProviderConfig {
            id: "room".into(),
            base_url: "mist-network://test".into(),
            models: vec!["room-model".into()],
            ..Default::default()
        }]);
        service
            .rooms
            .write()
            .unwrap()
            .insert("test".into(), session.clone());
        // An equally suitable legacy peer must never receive Responses traffic.
        session.consumer.handle_message(
            "a-legacy",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: Some(vec!["room-model".into()]),
                services: Some(vec![
                    protocol::SERVICE_CHAT.into(),
                    protocol::SERVICE_OAI.into(),
                    protocol::SERVICE_OAI_CHAT.into(),
                ]),
                voices: None,
            },
        );
        (service, session, rx)
    }

    async fn responses_route(
        base_url: String,
        room: bool,
    ) -> (
        Arc<super::super::ApiServer>,
        Option<tokio::task::JoinHandle<()>>,
    ) {
        raw_route(
            base_url,
            room,
            super::super::chat_proxy::Endpoint::Responses,
        )
        .await
    }

    async fn raw_route(
        base_url: String,
        room: bool,
        endpoint: super::super::chat_proxy::Endpoint,
    ) -> (
        Arc<super::super::ApiServer>,
        Option<tokio::task::JoinHandle<()>>,
    ) {
        let (service, responder) = if room {
            let (service, session, mut rx) = responses_room();
            session.consumer.handle_message(
                "z-modern",
                &ProtocolMessage::ProviderHello {
                    model_info: None,
                    models: Some(vec!["room-model".into()]),
                    services: Some(vec![endpoint.service().into()]),
                    voices: None,
                },
            );
            let consumer = session.oai.clone();
            let target = crate::config::ResolvedModel {
                base_url,
                api_key: "mock-key".into(),
                model: "chat-model".into(),
                reasoning_effort: None,
                voice: None,
                lang_voices: HashMap::new(),
            };
            let provider = oai_tunnel::TunnelProvider::new(
                Arc::new(move |peer, message| {
                    assert_eq!(peer, "consumer");
                    consumer.handle_message("z-modern", &message);
                }),
                Arc::new(move |path, body| {
                    assert_eq!(path, endpoint.path());
                    assert_eq!(body["model"], "room-model");
                    Ok(Some(target.clone()))
                }),
            )
            .with_chat_effort(Some("high".into()));
            let task = tokio::spawn(async move {
                while let Some((peer, message)) = rx.recv().await {
                    if let ProtocolMessage::OaiRequest { ref path, .. } = message {
                        assert_eq!(peer, "z-modern");
                        assert_eq!(path.as_deref(), Some(endpoint.path()));
                        provider.handle_message("consumer", message).await;
                        return;
                    }
                    assert!(matches!(message, ProtocolMessage::ConsumerHello));
                }
                panic!("missing Responses request");
            });
            (service, Some(task))
        } else {
            (
                service(vec![AiProviderConfig {
                    id: "http".into(),
                    base_url,
                    api_key: "mock-key".into(),
                    models: vec!["chat-model".into()],
                    ..Default::default()
                }]),
                None,
            )
        };
        let mut config = service.state.config();
        config.ai.default_ref = Some(crate::config::ModelRef {
            provider_id: if room { "room" } else { "http" }.into(),
            model: if room { "room-model" } else { "chat-model" }.into(),
        });
        config.ai.default_reasoning_effort = Some("high".into());
        service.state.set_config(config);
        (responses_server(service).await, responder)
    }

    fn responses_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    }

    const MULTIPART_TYPE: &str = "multipart/form-data; boundary=\"fixture-boundary\"";

    fn form_fixture(model: &str, path: &str) -> Vec<u8> {
        let mut form = format!("--fixture-boundary\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n").into_bytes();
        let fields: &[&str] = match path {
            "/audio/translations" => &["file"],
            "/images/variations" => &["image"],
            "/images/edits" => &["image[]", "image[]", "mask"],
            "/videos" => &["input_reference"],
            _ => panic!("unexpected fixture path"),
        };
        for (index, name) in fields.iter().enumerate() {
            form.extend_from_slice(format!(
                "--fixture-boundary\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"file-{index}.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n"
            ).as_bytes());
            form.extend_from_slice(&[index as u8, 0xff, 0x00, 0x80]);
            if *name == "mask" {
                // Cross at least one v1 tunnel chunk boundary.
                form.extend_from_slice(&vec![0xa1; 16 * 1024]);
            }
            form.extend_from_slice(b"\r\n");
        }
        form.extend_from_slice(b"--fixture-boundary\r\nContent-Disposition: form-data; name=\"vendor[]\"\r\n\r\none\r\n--fixture-boundary\r\nContent-Disposition: form-data; name=\"vendor[]\"\r\n\r\ntwo\r\n--fixture-boundary--\r\n");
        form
    }

    async fn multipart_route(
        base_url: String,
        room_route: bool,
        legacy: bool,
        path: &'static str,
    ) -> (
        Arc<super::super::ApiServer>,
        Option<tokio::task::JoinHandle<()>>,
    ) {
        let (service, task) = if room_route {
            let (service, session, mut rx) = responses_room();
            let peer_id = if legacy { "a-legacy" } else { "z-modern" };
            if !legacy {
                session.consumer.handle_message(
                    peer_id,
                    &ProtocolMessage::ProviderHello {
                        model_info: None,
                        models: Some(vec!["room-model".into()]),
                        services: Some(vec![
                            protocol::SERVICE_OAI.into(),
                            protocol::SERVICE_OAI_MULTIPART.into(),
                        ]),
                        voices: None,
                    },
                );
            }
            let consumer = session.oai.clone();
            let target = crate::config::ResolvedModel {
                base_url,
                api_key: "mock-key".into(),
                model: "upstream-model".into(),
                reasoning_effort: None,
                voice: None,
                lang_voices: HashMap::new(),
            };
            let provider = oai_tunnel::TunnelProvider::new(
                Arc::new(move |to, message| {
                    assert_eq!(to, "consumer");
                    consumer.handle_message(peer_id, &message);
                }),
                Arc::new(move |request_path, body| {
                    assert_eq!(request_path, path);
                    assert_eq!(body["model"], "room-model");
                    Ok(Some(target.clone()))
                }),
            );
            let task = tokio::spawn(async move {
                while let Some((peer, message)) = rx.recv().await {
                    if let ProtocolMessage::OaiRequest {
                        path: ref wire_path,
                        ref content_type,
                        seq,
                        last,
                        ..
                    } = message
                    {
                        assert_eq!(peer, peer_id);
                        if seq == 0 {
                            assert_eq!(wire_path.as_deref(), Some(path));
                            assert_eq!(
                                content_type.as_deref(),
                                Some(if legacy {
                                    "application/json"
                                } else {
                                    MULTIPART_TYPE
                                })
                            );
                        } else {
                            assert!(wire_path.is_none() && content_type.is_none());
                        }
                        provider.handle_message("consumer", message).await;
                        if last {
                            return;
                        }
                    } else {
                        assert!(matches!(message, ProtocolMessage::ConsumerHello));
                    }
                }
                panic!("missing multipart request");
            });
            (service, Some(task))
        } else {
            (
                service(vec![AiProviderConfig {
                    id: "http".into(),
                    base_url,
                    api_key: "mock-key".into(),
                    models: vec!["upstream-model".into()],
                    ..Default::default()
                }]),
                None,
            )
        };
        (responses_server(service).await, task)
    }

    #[tokio::test]
    async fn standard_multipart_routes_preserve_all_parts_except_model() {
        let _guard = crate::authz::TEST_LOCK.lock().await;
        crate::authz::test_reset();
        for (path, status, content_type, reply) in [
            (
                "/images/edits",
                200,
                "application/json",
                br#"{"data":[{"b64_json":"abc"}]}"#.as_slice(),
            ),
            (
                "/images/variations",
                422,
                "application/json",
                br#"{ "error":{"message":"fixture error"} }"#.as_slice(),
            ),
            (
                "/audio/translations",
                200,
                "application/x-subrip",
                b"1\r\n00:00:00,000 --> 00:00:01,000\r\nhello\r\n".as_slice(),
            ),
            (
                "/videos",
                201,
                "application/json",
                br#"{"id":"video-job"}"#.as_slice(),
            ),
        ] {
            for room_route in [false, true] {
                let model = if room_route {
                    "room-model"
                } else {
                    "upstream-model"
                };
                let body = form_fixture(model, path);
                let expected = form_fixture("upstream-model", path);
                let upstream = mock_raw("http", move |method, upstream_path, body| {
                    assert_eq!(method, "POST");
                    assert_eq!(upstream_path, format!("/v1{path}"));
                    assert_eq!(body, expected);
                    (status, content_type, reply.to_vec())
                })
                .await;
                let (server, task) =
                    multipart_route(upstream.provider.base_url.clone(), room_route, false, path)
                        .await;
                let prefix = if room_route && path != "/images/variations" {
                    "/v1/rooms/test"
                } else {
                    "/v1"
                };
                let url = format!("http://{}{prefix}{path}", server.addr());
                let response = responses_client()
                    .post(&url)
                    .header("Content-Type", MULTIPART_TYPE)
                    .body(body)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status().as_u16(), status);
                assert_eq!(response.headers()["content-type"], content_type);
                assert_eq!(response.bytes().await.unwrap().as_ref(), reply);
                if let Some(task) = task {
                    task.await.unwrap();
                }
                let records = upstream.requests.lock().unwrap();
                assert_eq!(records.len(), 1);
                let header = records[0].3.lines().find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-type")
                        .then_some(value.trim())
                });
                assert_eq!(header, Some(MULTIPART_TYPE));
                server.stop();
            }
        }
    }

    #[tokio::test]
    async fn legacy_multipart_peer_keeps_json_adapter_and_expanded_cap() {
        let _guard = crate::authz::TEST_LOCK.lock().await;
        crate::authz::test_reset();
        let path = "/images/edits";
        let upstream = mock("http", move |method, upstream_path, body| {
            assert_eq!((method, upstream_path), ("POST", "/v1/images/edits"));
            assert_eq!(*body, json!({"model":"upstream-model","image":"data:image/png;base64,UE5H","background":"true","scale":2.5}));
            (200, json!({"data":[]}))
        }).await;
        let (server, task) =
            multipart_route(upstream.provider.base_url.clone(), true, true, path).await;
        let simple = "--fixture-boundary\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nroom-model\r\n--fixture-boundary\r\nContent-Disposition: form-data; name=\"image\"; filename=\"fixture.png\"\r\nContent-Type: image/png\r\n\r\nPNG\r\n--fixture-boundary\r\nContent-Disposition: form-data; name=\"background\"\r\n\r\ntrue\r\n--fixture-boundary\r\nContent-Disposition: form-data; name=\"scale\"\r\n\r\n2.5\r\n--fixture-boundary--\r\n";
        let url = format!("http://{}/v1/rooms/test{path}", server.addr());
        let client = responses_client();
        let unknown = client
            .post(&url)
            .header("Content-Type", MULTIPART_TYPE)
            .body(simple.replace("room-model", "unknown-model"))
            .send()
            .await
            .unwrap();
        assert_eq!(unknown.status(), 404);
        let duplicate = form_fixture("room-model", path);
        let response = client
            .post(&url)
            .header("Content-Type", MULTIPART_TYPE)
            .body(duplicate)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        let large = simple.replace("PNG", &"x".repeat(oai_tunnel::MAX_BYTES * 3 / 4));
        assert!(large.len() < oai_tunnel::MAX_BYTES);
        let response = client
            .post(&url)
            .header("Content-Type", MULTIPART_TYPE)
            .body(large)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 413);
        let response = client
            .post(&url)
            .header("Content-Type", MULTIPART_TYPE)
            .body(simple)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        task.unwrap().await.unwrap();
        assert_eq!(upstream.requests.lock().unwrap().len(), 1);
        server.stop();
    }

    #[tokio::test]
    async fn new_multipart_only_routes_require_model_and_capable_peer() {
        let _guard = crate::authz::TEST_LOCK.lock().await;
        crate::authz::test_reset();
        let (service, _room, mut requests) = responses_room();
        let server = responses_server(service).await;
        let client = responses_client();
        for path in ["/images/variations", "/audio/translations"] {
            let url = format!("http://{}/v1/rooms/test{path}", server.addr());
            let response = client
                .post(&url)
                .header("Content-Type", "application/json")
                .body(r#"{"model":"room-model"}"#)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 415);
            let response = client
                .post(&url)
                .header("Content-Type", MULTIPART_TYPE)
                .body("--fixture-boundary--\r\n")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 400);
            let response = client
                .post(&url)
                .header("Content-Type", MULTIPART_TYPE)
                .body(form_fixture("room-model", path))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 404);
        }
        while let Ok((_, message)) = requests.try_recv() {
            assert!(matches!(message, ProtocolMessage::ConsumerHello));
        }
        server.stop();
    }

    #[tokio::test]
    async fn completions_preserves_body_status_and_content_type() {
        let _guard = crate::authz::TEST_LOCK.lock().await;
        crate::authz::test_reset();
        for (room, status) in [(false, 200), (true, 422)] {
            let model = if room { "room-model" } else { "chat-model" };
            let request = format!(
                r#"{{ "model" : "{model}", "prompt":["one","two"], "n":2,"temperature":0.40,"vendor":{{"z":1,"a":2}} }}"#
            );
            let expected = request.replace("room-model", "chat-model");
            let reply = br#"{ "choices":[{"text":"hello"},{"text":"world"}], "vendor":true }"#;
            let upstream = mock_raw("http", move |method, path, body| {
                assert_eq!(
                    (method, path, body),
                    ("POST", "/v1/completions", expected.as_bytes())
                );
                (status, "application/json; charset=utf-8", reply.to_vec())
            })
            .await;
            let (server, responder) = raw_route(
                upstream.provider.base_url.clone(),
                room,
                super::super::chat_proxy::Endpoint::Completions,
            )
            .await;
            let path = if room {
                "/v1/rooms/test/completions"
            } else {
                "/v1/completions"
            };
            let client = responses_client();
            let url = format!("http://{}{path}", server.addr());
            let invalid = client
                .post(&url)
                .json(&json!({"prompt":"hi"}))
                .send()
                .await
                .unwrap();
            assert_eq!(invalid.status(), 400);
            let response = client
                .post(&url)
                .header("Content-Type", "application/json")
                .body(request)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), status);
            assert_eq!(
                response.headers()["content-type"],
                "application/json; charset=utf-8"
            );
            assert_eq!(response.bytes().await.unwrap().as_ref(), reply);
            if let Some(task) = responder {
                task.await.unwrap();
            }
            assert_eq!(upstream.requests.lock().unwrap().len(), 1);
            server.stop();
        }
    }

    #[tokio::test]
    async fn responses_non_stream_preserves_body_status_and_content_type() {
        let _guard = crate::authz::TEST_LOCK.lock().await;
        crate::authz::test_reset();
        const JSON: &[u8] = br#"{ "id":"response-id", "output":[{"content":[{"type":"output_text","text":"hello"}]}],"usage":{"input_tokens":4,"output_tokens":3,"total_tokens":7} }"#;
        const ERROR: &[u8] = br#"{ "error":{"message":"fixture", "code":"invalid_value","type":"invalid_request_error"} }"#;
        for (room, path, extra, status, reply) in [
            (false, "/v1/responses", "", 200, JSON),
            (true, "/v1/responses", ", \"store\":true", 201, JSON),
            (
                true,
                "/v1/rooms/test/responses",
                ", \"store\":false",
                422,
                ERROR,
            ),
        ] {
            let model = if room { "room-model" } else { "chat-model" };
            let request = format!(
                r#"{{ "model" : "{model}", "input": "hi", "previous_response_id":"previous-id", "vendor":{{"b":2,"a":1}}{extra} }}"#
            );
            let expected = request.replace("room-model", "chat-model");
            let upstream = mock_raw("http", move |method, path, body| {
                assert_eq!(
                    (method, path, body),
                    ("POST", "/v1/responses", expected.as_bytes())
                );
                (status, "application/json; charset=utf-8", reply.to_vec())
            })
            .await;
            let (server, responder) =
                responses_route(upstream.provider.base_url.clone(), room).await;
            let response = responses_client()
                .post(format!("http://{}{path}", server.addr()))
                .header("Content-Type", "application/json")
                .body(request)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), status);
            assert_eq!(
                response.headers()["content-type"],
                "application/json; charset=utf-8"
            );
            assert_eq!(response.bytes().await.unwrap().as_ref(), reply);
            if let Some(task) = responder {
                task.await.unwrap();
            }
            assert_eq!(upstream.requests.lock().unwrap().len(), 1);
            server.stop();
        }
    }

    #[tokio::test]
    async fn responses_streams_incrementally_over_http_and_room() {
        let _guard = crate::authz::TEST_LOCK.lock().await;
        crate::authz::test_reset();
        use super::super::chat_proxy::Endpoint;
        let cases = [
            (
                Endpoint::Responses,
                b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\n".as_slice(),
                b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":4,\"output_tokens\":3,\"total_tokens\":7}}}\n\n".as_slice(),
                "input",
            ),
            (
                Endpoint::Completions,
                b"data: {\"choices\":[{\"text\":\"hello\"}]}\n\n".as_slice(),
                b"data: {\"choices\":[{\"text\":\"world\"}]}\n\ndata: [DONE]\n\n".as_slice(),
                "prompt",
            ),
        ];
        for (endpoint, first, rest, field) in cases {
            for room in [false, true] {
                let path = format!(
                    "{}{}",
                    if room { "/v1/rooms/test" } else { "/v1" },
                    endpoint.path()
                );
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
                let (release, wait) = tokio::sync::oneshot::channel();
                let upstream = tokio::spawn(async move {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut raw = Vec::new();
                    let mut buf = [0; 4096];
                    let (headers_end, len) = loop {
                        let n = socket.read(&mut buf).await.unwrap();
                        assert!(n > 0 && raw.len() < 128 * 1024);
                        raw.extend_from_slice(&buf[..n]);
                        if let Some(end) = raw.windows(4).position(|b| b == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&raw[..end]);
                            assert!(head.starts_with(&format!("POST /v1{} ", endpoint.path())));
                            let len: usize = head
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse().unwrap())
                                })
                                .unwrap();
                            break (end + 4, len);
                        }
                    };
                    while raw.len() < headers_end + len {
                        let n = socket.read(&mut buf).await.unwrap();
                        assert!(n > 0);
                        raw.extend_from_slice(&buf[..n]);
                    }
                    assert_eq!(
                        &raw[headers_end..headers_end + len],
                        format!(r#"{{"model":"chat-model","{field}":"hi","stream":true}}"#)
                            .as_bytes()
                    );
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", first.len() + rest.len()).as_bytes()).await.unwrap();
                    socket.write_all(first).await.unwrap();
                    wait.await.unwrap();
                    socket.write_all(rest).await.unwrap();
                });
                let (server, responder) = raw_route(base_url, room, endpoint).await;
                let model = if room { "room-model" } else { "chat-model" };
                let mut response = responses_client()
                    .post(format!("http://{}{path}", server.addr()))
                    .header("Content-Type", "application/json")
                    .body(format!(
                        r#"{{"model":"{model}","{field}":"hi","stream":true}}"#
                    ))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200);
                assert_eq!(
                    response.headers()["content-type"],
                    "text/event-stream; charset=utf-8"
                );
                let mut received = Vec::new();
                while received.len() < first.len() {
                    let chunk = tokio::time::timeout(Duration::from_secs(2), response.chunk())
                        .await
                        .expect("first event must arrive before upstream finishes")
                        .unwrap()
                        .unwrap();
                    received.extend_from_slice(&chunk);
                }
                assert_eq!(received, first);
                release.send(()).unwrap();
                while let Some(chunk) = response.chunk().await.unwrap() {
                    received.extend_from_slice(&chunk);
                }
                assert_eq!(received, [first, rest].concat());
                upstream.await.unwrap();
                if let Some(task) = responder {
                    task.await.unwrap();
                }
                server.stop();
            }
        }
    }

    #[tokio::test]
    async fn responses_never_falls_back_to_legacy_or_relays_lifecycle_routes() {
        let _guard = crate::authz::TEST_LOCK.lock().await;
        crate::authz::test_reset();
        let (service, session, mut requests) = responses_room();
        for (peer, models) in [
            ("other-model-peer", Some(vec!["other-model".into()])),
            ("unknown-model-peer", None),
        ] {
            session.consumer.handle_message(
                peer,
                &ProtocolMessage::ProviderHello {
                    model_info: None,
                    models,
                    services: Some(vec![protocol::SERVICE_OAI_RESPONSES.into()]),
                    voices: None,
                },
            );
        }
        let server = responses_server(service).await;
        let client = responses_client();
        for base in ["/v1", "/v1/rooms/test"] {
            let response = client
                .post(format!("http://{}{base}/responses", server.addr()))
                .json(&json!({"model":"room-model","input":"hello","stream":true}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 404);
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["error"]["code"], "unsupported_service");
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("No provider supports the Responses API")
            );
            for (method, path) in [
                (reqwest::Method::GET, "response-id"),
                (reqwest::Method::DELETE, "response-id"),
                (reqwest::Method::POST, "response-id/cancel"),
                (reqwest::Method::GET, "response-id/input_items"),
            ] {
                let response = client
                    .request(
                        method,
                        format!("http://{}{base}/responses/{path}", server.addr()),
                    )
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), 404);
                let body: Value = response.json().await.unwrap();
                assert_eq!(body["error"]["code"], "unsupported_path");
            }
        }
        while let Ok((_, msg)) = requests.try_recv() {
            assert!(matches!(msg, ProtocolMessage::ConsumerHello));
        }
        server.stop();
    }

    #[tokio::test]
    async fn responses_local_room_provider_advertises_service_and_meters_output() {
        let _guard = crate::authz::TEST_LOCK.lock().await;
        crate::authz::test_reset();
        let mut upstream = mock("http", |method, path, body| {
            assert_eq!((method, path), ("POST", "/v1/responses"));
            assert_eq!(*body, json!({"model":"chat-model","input":"hi"}));
            (200, json!({"output":[{"content":[{"type":"output_text","text":"one"},{"type":"output_text","text":"two"}]}],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}))
        }).await;
        upstream.provider.models = vec!["chat-model".into()];
        let (service, session, mut requests) = responses_room();
        let mut config = service.state.config();
        let reference = crate::config::ModelRef {
            provider_id: "http".into(),
            model: "chat-model".into(),
        };
        config.ai.providers[0].shared = vec![reference.clone()];
        config.ai.providers.push(upstream.provider.clone());
        config.ai.default_ref = Some(reference);
        config.ai.default_reasoning_effort = Some("high".into());
        service.state.set_config(config.clone());
        let provider = super::super::build_provider(&session, &config.ai, &config.ai.providers[0])
            .await
            .unwrap();
        assert!(
            provider
                .services()
                .iter()
                .any(|service| service == protocol::SERVICE_OAI_RESPONSES)
        );
        *session.provider.write().unwrap() = Some(provider);
        let server = responses_server(service).await;
        let token = crate::authz::test_command(
            "authz.token.create",
            json!({"name":"responses fixture","limits":{"max_requests":1}}),
        )
        .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
        crate::authz::test_command("authz.api.set", json!({"require_token":true})).unwrap();
        let response = responses_client()
            .post(format!("http://{}/v1/rooms/test/responses", server.addr()))
            .bearer_auth(&token)
            .json(&json!({"model":"chat-model","input":"hi"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let _: Value = response.json().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let usage =
                    crate::authz::test_command("authz.usage", json!({"service":"ai"})).unwrap();
                if let Some(row) = usage["ai"].as_array().unwrap().first()
                    && row["requests"] == 1
                {
                    assert_eq!(row["output_chars"], 6);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        while let Ok((_, msg)) = requests.try_recv() {
            assert!(matches!(msg, ProtocolMessage::ConsumerHello));
        }
        server.stop();
        crate::authz::test_reset();
    }

    #[tokio::test]
    async fn game_and_motion_select_http_providers_by_model() {
        const GAME: &str = r#"{ "model":"game-model", "image":"AA==", "game":{"z":0,"a":1} }"#;
        const MOTION: &str = r#"{ "model":"motion-model", "start":[0,1], "format":"csv" }"#;
        const CLIPS: &str = "/motion/clips?tag=a+b&model=motion%2Dmodel&tag=%2B";
        const CSV: &[u8] = b"frame,joint\r\n0,1\r\n";
        let game_reply =
            serde_json::to_vec_pretty(&json!({"id":ID,"data":[{"url":"kept"}]})).unwrap();
        let expected = game_reply.clone();
        let mut game = mock_raw("game", move |method, path, body| {
            assert_eq!(
                (method, path, body),
                ("POST", "/v1/game/act", GAME.as_bytes())
            );
            (202, "application/json", game_reply.clone())
        })
        .await;
        game.provider.models = vec!["game-model".into()];
        let mut motion = mock_raw("motion", |method, path, body| {
            match (method, path.strip_prefix("/v1").unwrap()) {
                ("POST", "/motion/inbetween") => assert_eq!(body, MOTION.as_bytes()),
                ("GET", "/motion/skeletons/motion-model" | CLIPS) => assert!(body.is_empty()),
                _ => panic!("unexpected request {method} {path}"),
            }
            (200, "text/csv", CSV.to_vec())
        })
        .await;
        motion.provider.models = vec!["motion-model".into()];
        let service = service(vec![game.provider.clone(), motion.provider.clone()]);
        for (method, path, body, status, mime, bytes) in [
            (
                "POST",
                "/game/act",
                Some(GAME),
                202,
                "application/json",
                expected.as_slice(),
            ),
            (
                "POST",
                "/motion/inbetween",
                Some(MOTION),
                200,
                "text/csv",
                CSV,
            ),
            (
                "GET",
                "/motion/skeletons/motion%2Dmodel",
                None,
                200,
                "text/csv",
                CSV,
            ),
            ("GET", CLIPS, None, 200, "text/csv", CSV),
        ] {
            let mut req = request(method, path, None);
            req.body = body.map(|s| s.as_bytes().to_vec());
            let response = service.clone().relay(req).await.unwrap();
            assert_eq!(response.status, status);
            assert_eq!(response.content_type, mime);
            assert_eq!(response.body, bytes);
        }
        let response = service
            .clone()
            .relay(request("GET", "/motion/clips", None))
            .await
            .unwrap();
        assert_eq!(response.status, 400);
        assert_eq!(
            value(response)["error"]["code"],
            "missing_required_parameter"
        );
        assert_eq!(game.requests.lock().unwrap().len(), 1);
        assert_eq!(motion.requests.lock().unwrap().len(), 3);
        assert!(service.relay_jobs.snapshot().is_empty());
    }

    #[tokio::test]
    async fn embeddings_and_moderations_select_http_providers() {
        let mut embed = mock("embed", |method, path, body| {
            assert_eq!((method, path), ("POST", "/v1/embeddings"));
            assert_eq!(
                *body,
                json!({"model":"embed-model","input":["one","two"],"dimensions":3})
            );
            (200, json!({"data":[{"embedding":[1,2,3]}]}))
        })
        .await;
        embed.provider.models = vec!["embed-model".into()];
        let mut moderation = mock("moderation", |method, path, body| {
            assert_eq!((method, path), ("POST", "/v1/moderations"));
            assert_eq!(*body, json!({"model":"moderation-model","input":"one"}));
            (200, json!({"results":[{"flagged":false}]}))
        })
        .await;
        moderation.provider.models = vec!["moderation-model".into()];
        let service = service(vec![embed.provider.clone(), moderation.provider.clone()]);
        for (path, body, expected) in [
            (
                "/embeddings",
                json!({"model":"embed-model","input":["one","two"],"dimensions":3}),
                json!({"data":[{"embedding":[1,2,3]}]}),
            ),
            (
                "/moderations",
                json!({"model":"moderation-model","input":"one"}),
                json!({"results":[{"flagged":false}]}),
            ),
        ] {
            let result = service
                .clone()
                .relay(request("POST", path, Some(body)))
                .await
                .unwrap();
            assert_eq!(result.status, 200);
            assert_eq!(value(result), expected);
            assert_eq!(
                service
                    .clone()
                    .relay(request("POST", path, Some(json!({"input":"one"}))))
                    .await
                    .unwrap()
                    .status,
                400
            );
        }
        assert_eq!(embed.requests.lock().unwrap().len(), 1);
        assert_eq!(moderation.requests.lock().unwrap().len(), 1);
        assert!(service.relay_jobs.snapshot().is_empty());
    }

    #[tokio::test]
    async fn embeddings_and_moderations_select_room_peers_by_model() {
        use base64::Engine as _;

        let cases = [
            ("embed-peer", "/embeddings", "embed-model"),
            ("moderation-peer", "/moderations", "moderation-model"),
        ];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let room = room(Arc::new(move |peer, message| {
            tx.send((peer.to_string(), message)).unwrap();
        }));
        let service = service(vec![AiProviderConfig {
            id: "room".into(),
            base_url: "mist-network://test".into(),
            models: cases
                .iter()
                .map(|(_, _, model)| model.to_string())
                .collect(),
            ..Default::default()
        }]);
        service
            .rooms
            .write()
            .unwrap()
            .insert("test".into(), room.clone());
        for (peer, _, model) in cases {
            assert!(room.consumer.handle_message(
                peer,
                &ProtocolMessage::ProviderHello {
                    model_info: None,
                    models: Some(vec![model.into()]),
                    // Built-in providers advertise chat and oai together;
                    // the unscoped model catalog uses chat advertisements.
                    services: Some(vec![
                        protocol::SERVICE_CHAT.into(),
                        protocol::SERVICE_OAI.into()
                    ]),
                    voices: None,
                }
            ));
        }
        let oai = room.oai.clone();
        let responder = tokio::spawn(async move {
            for (expected_peer, expected_path, model) in cases {
                for _ in 0..2 {
                    loop {
                        let (peer, message) = rx.recv().await.unwrap();
                        let ProtocolMessage::OaiRequest {
                            id,
                            seq,
                            last,
                            data,
                            method,
                            path,
                            ..
                        } = message
                        else {
                            assert!(matches!(message, ProtocolMessage::ConsumerHello));
                            continue;
                        };
                        assert_eq!(peer, expected_peer);
                        assert_eq!(path.as_deref(), Some(expected_path));
                        assert_eq!(method.as_deref(), Some("POST"));
                        assert_eq!(seq, 0);
                        assert!(last);
                        let body: Value = serde_json::from_slice(
                            &base64::engine::general_purpose::STANDARD
                                .decode(data)
                                .unwrap(),
                        )
                        .unwrap();
                        assert_eq!(body, json!({"model":model,"input":"hello"}));
                        oai.handle_message(
                            &peer,
                            &ProtocolMessage::OaiResponse {
                                id,
                                seq: 0,
                                last: true,
                                data: base64::engine::general_purpose::STANDARD.encode(b"{}"),
                                status: Some(200),
                                content_type: Some("application/json".into()),
                            },
                        );
                        break;
                    }
                }
            }
        });
        for (_, path, model) in cases {
            let req = || request("POST", path, Some(json!({"model":model,"input":"hello"})));
            for response in [
                tokio::time::timeout(Duration::from_secs(5), room.clone().relay(req()))
                    .await
                    .unwrap()
                    .unwrap(),
                tokio::time::timeout(Duration::from_secs(5), service.clone().relay(req()))
                    .await
                    .unwrap()
                    .unwrap(),
            ] {
                assert_eq!(response.status, 200);
                assert_eq!(response.body, b"{}");
            }
        }
        responder.await.unwrap();
        assert!(room.relay_jobs.snapshot().is_empty());
        assert!(service.relay_jobs.snapshot().is_empty());
    }

    #[tokio::test]
    async fn unscoped_vision_chat_forwards_raw_http_body_and_adapts_sse() {
        const VISION: &str = r#"{ "model":"game-model", "temperature":0.4, "stream":false, "messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]}], "extra":{"z":1,"a":2} }"#;
        const REPLY: &[u8] = br#"{ "choices": [{"message":{"content":"image answer"}}] }"#;
        let _guard = crate::authz::TEST_LOCK.lock().await;
        crate::authz::test_reset();
        let requests = std::sync::atomic::AtomicUsize::new(0);
        let mut upstream = mock_raw("vision", move |method, path, body| {
            assert_eq!((method, path), ("POST", "/v1/chat/completions"));
            if requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                assert_eq!(body, VISION.as_bytes());
            }
            (200, "application/json", REPLY.to_vec())
        })
        .await;
        upstream.provider.models = vec!["game-model".into()];
        let service = service(vec![upstream.provider.clone()]);
        let relay: super::super::api_server::RelayFn =
            Arc::new(move |request| Box::pin(service.clone().relay(request)));
        let server = super::super::api_server::ApiServer::start_with_rooms(
            "127.0.0.1:0",
            Arc::new(|messages, _, model, _| {
                Box::pin(async move {
                    assert_eq!(model.as_deref(), Some("game-model"));
                    assert_eq!(messages[0].content, "text prompt");
                    Ok("text answer".to_string().into())
                })
            }),
            Arc::new(Vec::new),
            Arc::new(|_, _| Box::pin(async { anyhow::bail!("unused") })),
            Arc::new(|_| Box::pin(async { anyhow::bail!("unused") })),
            None,
            Some(relay),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let url = format!("http://{}/v1/chat/completions", server.addr());
        let post = |body: String| {
            client
                .post(&url)
                .header("content-type", "application/json")
                .body(body)
                .send()
        };
        let json = post(VISION.into()).await.unwrap();
        assert_eq!(json.status(), 200);
        assert_eq!(json.bytes().await.unwrap().as_ref(), REPLY);
        let sse = post(VISION.replace("\"stream\":false", "\"stream\":true"))
            .await
            .unwrap();
        assert_eq!(sse.status(), 200);
        assert!(
            sse.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/event-stream")
        );
        let sse = sse.text().await.unwrap();
        assert!(sse.contains("image answer"));
        assert!(sse.contains("data: [DONE]"));
        let text = post(
            r#"{"model":"game-model","messages":[{"role":"user","content":"text prompt"}]}"#.into(),
        )
        .await
        .unwrap();
        assert_eq!(text.status(), 200);
        assert_eq!(
            text.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
            "text answer"
        );
        let calls = upstream.requests.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|(_, _, sent, head)| {
            sent["temperature"] == 0.4
                && sent["stream"] == false
                && sent
                    .pointer("/messages/0/content/0/image_url/url")
                    .and_then(Value::as_str)
                    == Some("data:image/png;base64,AA==")
                && head
                    .to_ascii_lowercase()
                    .contains("authorization: bearer mock-key")
        }));
        server.stop();
    }

    #[tokio::test]
    async fn image_edits_route_to_http_preserve_large_binary_and_json_without_jobs() {
        let image = vec![0xa5; oai_tunnel::MAX_BYTES + 1];
        let expected = image.clone();
        let json =
            serde_json::to_vec_pretty(&json!({"id":ID,"data":[{"url":"unchanged"}]})).unwrap();
        let expected_json = json.clone();
        let base64_json =
            serde_json::to_vec_pretty(&json!({"id":ID,"data":[{"b64_json":"AA=="}]})).unwrap();
        let expected_base64_json = base64_json.clone();
        let mut upstream = mock_bytes("images", move |method, path, body| {
            assert_eq!(method, "POST");
            assert_eq!(path, "/v1/images/edits");
            assert_eq!(body["model"], "image-model");
            assert_eq!(body["image"], "data:image/png;base64,AA==");
            assert_eq!(body["temperature"], 0.7);
            if body["response_format"] == "binary" {
                (200, "image/png", image.clone())
            } else if body["response_format"] == "b64_json" {
                (200, "application/json", base64_json.clone())
            } else {
                (200, "application/json", json.clone())
            }
        })
        .await;
        upstream.provider.models = vec!["image-model".into()];
        let service = service(vec![upstream.provider.clone()]);
        for (format, content_type, expected) in [
            ("binary", "image/png", expected),
            ("url", "application/json", expected_json),
            ("b64_json", "application/json", expected_base64_json),
        ] {
            let response = service
                .clone()
                .relay(request(
                    "POST",
                    "/images/edits",
                    Some(json!({
                        "model":"image-model", "image":"data:image/png;base64,AA==",
                        "response_format":format, "temperature":0.7
                    })),
                ))
                .await
                .unwrap();
            assert_eq!(response.status, 200);
            assert_eq!(response.content_type, content_type);
            assert_eq!(response.body, expected);
            assert!(service.relay_jobs.snapshot().is_empty());
        }
        let calls = upstream.requests.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls.iter().all(|(_, _, _, headers)| {
            headers
                .to_ascii_lowercase()
                .contains("authorization: bearer mock-key")
        }));
    }

    #[tokio::test]
    async fn image_generations_route_to_http_with_large_response_cap() {
        let bytes = vec![b'a'; oai_tunnel::MAX_BYTES + 1];
        let expected = bytes.clone();
        let mut upstream = mock_bytes("image", move |method, path, body| {
            assert_eq!(method, "POST");
            assert_eq!(path, "/v1/images/generations");
            assert_eq!(body, &json!({"model":"image-model","prompt":"hello","n":2}));
            (200, "application/json", bytes.clone())
        })
        .await;
        upstream.provider.models = vec!["image-model".into()];
        let service = service(vec![upstream.provider.clone()]);
        let response = service
            .clone()
            .relay(request(
                "POST",
                "/images/generations",
                Some(json!({"model":"image-model","prompt":"hello","n":2})),
            ))
            .await
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, expected);
        assert!(service.relay_jobs.snapshot().is_empty());
    }

    #[tokio::test]
    async fn media_jobs_route_by_family_and_merge_lists_http_direct() {
        let mut upstreams = Vec::new();
        for (family, op) in oai_tunnel::media_kinds() {
            let mut upstream = mock_bytes(op, move |method, path, body| {
                let job = json!({"id":"same-id","status":"completed","created_at":3,"family":op,"url":"unchanged"});
                let (status, value) = match method {
                    "POST" => {
                        assert_eq!(path, format!("/v1{family}"));
                        assert_eq!(body["model"], format!("{op}-model"));
                        (201, job)
                    }
                    "GET" if path == format!("/v1{family}") => (200, json!({"object":"list","data":[job,job,{"id":"old","created":1},{"id":"new","created_at":9},{"id":"bad.id"}]})),
                    "GET" if path.contains("/content") => {
                        assert_eq!(path, format!("/v1{family}/same-id/content?variant=preview"));
                        return (206, "application/octet-stream", b"content".to_vec());
                    }
                    "GET" => { assert_eq!(path, format!("/v1{family}/same-id")); (200, job) }
                    "DELETE" => { assert_eq!(path, format!("/v1{family}/same-id")); (200, json!({"deleted":true})) }
                    _ => panic!("unexpected request"),
                };
                (status, "application/json", serde_json::to_vec(&value).unwrap())
            }).await;
            upstream.provider.models = vec![format!("{op}-model")];
            upstreams.push(upstream);
        }
        let service = service(upstreams.iter().map(|u| u.provider.clone()).collect());
        for (family, op) in oai_tunnel::media_kinds() {
            let response = service
                .clone()
                .relay(request(
                    "POST",
                    family,
                    Some(json!({"model":format!("{op}-model"),"prompt":"hello"})),
                ))
                .await
                .unwrap();
            assert_eq!(response.status, 201);
            assert_eq!(value(response)["url"], "unchanged");
        }
        assert_eq!(service.relay_jobs.snapshot().len(), 2);
        for (i, (family, op)) in oai_tunnel::media_kinds().enumerate() {
            let path = format!("{family}/same-id");
            let list = value(
                service
                    .clone()
                    .relay(request("GET", family, None))
                    .await
                    .unwrap(),
            );
            assert_eq!(list["data"].as_array().unwrap().len(), 3);
            assert_eq!(list["data"][0]["id"], "new");
            assert_eq!(list["data"][1]["family"], op);
            assert_eq!(list["data"][2]["id"], "old");
            assert_eq!(
                value(
                    service
                        .clone()
                        .relay(request("GET", &path, None))
                        .await
                        .unwrap()
                )["family"],
                op
            );
            let content = service
                .clone()
                .relay(request(
                    "GET",
                    &format!("{path}/content?range=0-6&variant=preview"),
                    None,
                ))
                .await
                .unwrap();
            assert_eq!(content.status, 206);
            assert_eq!(content.body, b"content");
            assert_eq!(
                service
                    .clone()
                    .relay(request("GET", &format!("{path}/content?variant=BAD"), None))
                    .await
                    .unwrap()
                    .status,
                400
            );
            for (method, invalid) in [
                ("GET", format!("{family}/bad.id")),
                ("DELETE", format!("{path}/content")),
            ] {
                assert_eq!(
                    service
                        .clone()
                        .relay(request(method, &invalid, None))
                        .await
                        .unwrap()
                        .status,
                    404
                );
            }
            assert_eq!(
                service
                    .clone()
                    .relay(request("DELETE", &path, None))
                    .await
                    .unwrap()
                    .status,
                200
            );
            assert_eq!(
                service
                    .clone()
                    .relay(request("GET", &path, None))
                    .await
                    .unwrap()
                    .status,
                404
            );
            let calls = upstreams[i].requests.lock().unwrap();
            assert_eq!(calls.len(), 5);
            assert!(
                calls[3]
                    .3
                    .to_ascii_lowercase()
                    .contains("range: bytes=0-6\r\n")
            );
        }
        assert!(service.relay_jobs.snapshot().is_empty());
    }

    #[tokio::test]
    async fn post_records_provider_and_unknown_jobs_are_not_found() {
        let a = mock("a", |method, _, body| {
            if method == "POST" {
                assert_eq!(body["model"], "3d-model");
            }
            (
                if method == "POST" { 202 } else { 200 },
                json!({"id":ID,"backend":"a"}),
            )
        })
        .await;
        let b = mock("b", |_, _, _| (200, json!({"backend":"b"}))).await;
        let service = service(vec![a.provider.clone(), b.provider.clone()]);
        // No built-in default model: an omitted id is a 400, never routed.
        for model in [json!(null), json!("")] {
            let response = service
                .clone()
                .relay(request(
                    "POST",
                    "/3d/generations",
                    Some(json!({"image":"a","model":model})),
                ))
                .await
                .unwrap();
            assert_eq!(response.status, 400);
            assert_eq!(value(response)["error"]["param"], "model");
        }
        let response = service
            .clone()
            .relay(request(
                "POST",
                "/3d/generations",
                Some(json!({"image":"a","model":"3d-model"})),
            ))
            .await
            .unwrap();
        assert_eq!(response.status, 202);
        let response = service
            .clone()
            .relay(request("GET", &format!("/3d/generations/{ID}"), None))
            .await
            .unwrap();
        assert_eq!(value(response)["backend"], "a");
        let response = service
            .clone()
            .relay(request("GET", &format!("/3d/generations/{OTHER}"), None))
            .await
            .unwrap();
        assert_eq!(response.status, 404);
        let response = service
            .clone()
            .relay(request(
                "POST",
                "/3d/generations",
                Some(json!({"model":"missing"})),
            ))
            .await;
        assert!(
            response
                .err()
                .unwrap()
                .downcast_ref::<super::super::ModelNotFound>()
                .is_some()
        );
        let mut config = service.state.config();
        config.ai.providers[0].enabled = false;
        service.state.set_config(config);
        assert!(
            service
                .clone()
                .relay(request("GET", &format!("/3d/generations/{ID}"), None))
                .await
                .is_err()
        );
        let calls = a.requests.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|(_, _, _, headers)| {
            headers
                .to_ascii_lowercase()
                .contains("authorization: bearer mock-key")
        }));
    }

    #[tokio::test]
    async fn list_unions_bound_routes_deduplicates_and_sorts() {
        let a = mock("a", |_, _, _| {
            (
                200,
                json!({"object":"list","data":[{"id":ID,"created":1,"owner":"a"}]}),
            )
        })
        .await;
        let b = mock("b", |_, _, _| {
            (
                200,
                json!({"data":[{"id":ID,"created":9,"owner":"b"},{"id":OTHER,"created":3}]}),
            )
        })
        .await;
        let service = service(vec![a.provider.clone(), b.provider.clone()]);
        service.relay_jobs.remember(
            &json_response(202, json!({"id":ID})),
            Route::Http {
                provider_id: "a".into(),
            },
        );
        service.relay_jobs.remember(
            &json_response(202, json!({"id":OTHER})),
            Route::Http {
                provider_id: "b".into(),
            },
        );
        let response = value(
            service
                .relay(request("GET", "/3d/generations", None))
                .await
                .unwrap(),
        );
        assert_eq!(response["data"].as_array().unwrap().len(), 2);
        assert_eq!(response["data"][0]["id"], OTHER);
        assert_eq!(response["data"][1]["owner"], "a");
        assert_eq!(a.requests.lock().unwrap().len(), 1);
        assert_eq!(b.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn voices_preserve_http_response_and_fall_back_to_alias() {
        let a = mock("a", |_, path, _| match path {
            "/v1/audio/voices" => (404, json!({"error":"missing"})),
            "/v1/voices" => (
                200,
                json!({"voices":[{"id":"custom","backends":["tts"]}],"count":1}),
            ),
            _ => panic!("unexpected path: {path}"),
        })
        .await;
        let service = service(vec![a.provider.clone()]);
        assert_eq!(
            service
                .clone()
                .relay(request("GET", "/audio/voices", None))
                .await
                .unwrap()
                .status,
            404
        );
        let mut config = service.state.config();
        config.ai.tts = Some(VoiceConfig {
            provider_id: "a".into(),
            model: "tts-model".into(),
            ..Default::default()
        });
        service.state.set_config(config);
        let result = service
            .relay(request("GET", "/audio/voices", None))
            .await
            .unwrap();
        assert_eq!(result.status, 200);
        assert_eq!(value(result)["voices"][0]["backends"], json!(["tts"]));
        assert_eq!(a.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn lifecycle_aggregates_health_and_loaded_models_per_origin() {
        let a = mock("a", |method, path, _| match (method, path) {
            ("GET", "/health") => (200, json!({"status":"ok"})),
            ("GET", "/api/ps") => (
                200,
                json!({"models":[{"name":"loaded","backend":"gpu"},{"model":"other"}]}),
            ),
            _ => panic!("unexpected path: {path}"),
        })
        .await;
        let b = mock("ext:app:b", |_, _, _| (404, json!({"error":"missing"}))).await;
        let mut disabled = a.provider.clone();
        disabled.id = "disabled".into();
        disabled.enabled = false;
        let room = AiProviderConfig {
            id: "room".into(),
            base_url: "mist-network://test".into(),
            ..Default::default()
        };
        let providers = vec![a.provider.clone(), b.provider.clone(), disabled, room];
        let health = lifecycle(&providers, &request("GET", "/health", None))
            .await
            .unwrap();
        assert_eq!(health.status, 200);
        assert_eq!(
            value(health)["backends"],
            json!({"a":"ok","ext:app:b":"unreachable"})
        );
        let ps = value(
            lifecycle(&providers, &request("GET", "/api/ps", None))
                .await
                .unwrap(),
        );
        assert_eq!(ps["models"][0]["backend"], "a/gpu");
        assert_eq!(ps["models"][1]["backend"], "a");
        assert_eq!(ps["models"].as_array().unwrap().len(), 2);
        assert!(
            a.requests
                .lock()
                .unwrap()
                .iter()
                .all(|(_, path, _, headers)| !path.starts_with("/v1")
                    && headers
                        .to_ascii_lowercase()
                        .contains("authorization: bearer mock-key"))
        );
    }

    #[tokio::test]
    async fn game_motion_and_unscoped_vision_use_room_oai_model_discovery() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD;

        const CLIPS: &str = "/motion/clips?model=motion%2Dmodel&tag=a+b";
        let cases = [
            (
                "game-peer",
                "POST",
                "/game/act",
                r#"{ "model":"game-model","image":"AA==" }"#,
            ),
            (
                "motion-peer",
                "POST",
                "/motion/inbetween",
                r#"{ "model":"motion-model","target":[1] }"#,
            ),
            ("motion-peer", "GET", "/motion/skeletons/motion%2Dmodel", ""),
            ("motion-peer", "GET", CLIPS, ""),
            (
                "game-peer",
                "POST",
                "/chat/completions",
                r#"{"messages":[{"content":[{"image_url":{"url":"data:image/png;base64,AA=="},"type":"image_url"}],"role":"user"}],"model":"game-model","stream":false,"temperature":0.4}"#,
            ),
        ];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let room = room(Arc::new(move |peer, message| {
            tx.send((peer.to_string(), message)).unwrap();
        }));
        let service = service(vec![AiProviderConfig {
            id: "room".into(),
            base_url: "mist-network://test".into(),
            ..Default::default()
        }]);
        service
            .rooms
            .write()
            .unwrap()
            .insert("test".into(), room.clone());
        for (peer, service, model) in [
            ("chat-peer", protocol::SERVICE_CHAT, "game-model"),
            ("game-peer", protocol::SERVICE_OAI, "game-model"),
            ("motion-peer", protocol::SERVICE_OAI, "motion-model"),
        ] {
            assert!(room.consumer.handle_message(
                peer,
                &ProtocolMessage::ProviderHello {
                    model_info: None,
                    models: Some(vec![model.into()]),
                    services: Some(vec![service.into()]),
                    voices: None,
                }
            ));
        }
        let oai = room.oai.clone();
        let responder = tokio::spawn(async move {
            for (expected_peer, expected_method, expected_path, expected_body) in cases {
                loop {
                    let (peer, message) = rx.recv().await.unwrap();
                    let ProtocolMessage::OaiRequest {
                        id,
                        seq,
                        last,
                        data,
                        method,
                        path,
                        ..
                    } = message
                    else {
                        assert!(matches!(message, ProtocolMessage::ConsumerHello));
                        continue;
                    };
                    assert_eq!(peer, expected_peer);
                    assert_eq!(seq, 0);
                    assert!(last);
                    assert_eq!(method.as_deref(), Some(expected_method));
                    assert_eq!(path.as_deref(), Some(expected_path));
                    assert_eq!(STANDARD.decode(data).unwrap(), expected_body.as_bytes());
                    oai.handle_message(
                        &peer,
                        &ProtocolMessage::OaiResponse {
                            id,
                            seq: 0,
                            last: true,
                            data: STANDARD.encode(b"frame,joint\r\n0,1\r\n"),
                            status: Some(202),
                            content_type: Some("text/csv".into()),
                        },
                    );
                    break;
                }
            }
        });
        for (_, method, path, body) in cases {
            let mut request = request(method, path, None);
            request.body = (!body.is_empty()).then(|| body.as_bytes().to_vec());
            let response = tokio::time::timeout(Duration::from_secs(5), async {
                if path == "/chat/completions" {
                    service.clone().relay(request).await
                } else {
                    room.clone().relay(request).await
                }
            })
            .await
            .unwrap()
            .unwrap();
            assert_eq!(response.status, 202);
            assert_eq!(response.content_type, "text/csv");
            assert_eq!(response.body, b"frame,joint\r\n0,1\r\n");
        }
        assert!(room.relay_jobs.snapshot().is_empty());
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn image_edits_use_room_model_discovery_without_recording_jobs() {
        use base64::Engine as _;

        let _guard = crate::authz::TEST_LOCK.lock().await;
        let service = service(vec![AiProviderConfig {
            id: "room".into(),
            base_url: "mist-network://test".into(),
            models: vec!["image-model".into()],
            ..Default::default()
        }]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let room = room(Arc::new(move |peer, message| {
            tx.send((peer.to_string(), message)).unwrap();
        }));
        service
            .rooms
            .write()
            .unwrap()
            .insert("test".into(), room.clone());
        for (peer, service_tag, model) in [
            ("chat-peer", protocol::SERVICE_CHAT, "image-model"),
            ("other-peer", protocol::SERVICE_OAI, "upscale-model"),
            ("image-peer", protocol::SERVICE_OAI, "image-model"),
        ] {
            assert!(room.consumer.handle_message(
                peer,
                &ProtocolMessage::ProviderHello {
                    model_info: None,
                    models: Some(vec![model.into()]),
                    services: Some(vec![service_tag.into()]),
                    voices: None,
                }
            ));
        }
        // A job-shaped fixture catches accidental registration at either hop.
        let bytes =
            serde_json::to_vec_pretty(&json!({"id":ID,"data":[{"url":"unchanged"}]})).unwrap();
        let expected = bytes.clone();
        let oai = room.oai.clone();
        let task = tokio::spawn(async move {
            let mut requests = 0;
            while requests < 4 {
                let (peer, message) = rx.recv().await.unwrap();
                match message {
                    ProtocolMessage::ConsumerHello => {}
                    ProtocolMessage::OaiRequest {
                        id,
                        seq,
                        last,
                        data,
                        method,
                        path,
                        ..
                    } => {
                        assert_eq!(peer, "image-peer");
                        assert_eq!(seq, 0);
                        assert!(last);
                        assert_eq!(method.as_deref(), Some("POST"));
                        assert_eq!(
                            path.as_deref(),
                            Some(if requests < 2 {
                                "/images/edits"
                            } else {
                                "/images/generations"
                            })
                        );
                        let body: Value = serde_json::from_slice(
                            &base64::engine::general_purpose::STANDARD
                                .decode(data)
                                .unwrap(),
                        )
                        .unwrap();
                        assert_eq!(body, json!({"model":"image-model","scale":2}));
                        oai.handle_message(
                            &peer,
                            &ProtocolMessage::OaiResponse {
                                id,
                                seq: 0,
                                last: true,
                                data: base64::engine::general_purpose::STANDARD.encode(&bytes),
                                status: Some(200),
                                content_type: Some("application/json".into()),
                            },
                        );
                        requests += 1;
                    }
                    _ => panic!("unexpected room message"),
                }
            }
        });
        for path in ["/images/edits", "/images/generations"] {
            let make_request =
                || request("POST", path, Some(json!({"model":"image-model","scale":2})));
            for response in [
                tokio::time::timeout(Duration::from_secs(5), room.clone().relay(make_request()))
                    .await
                    .unwrap()
                    .unwrap(),
                tokio::time::timeout(
                    Duration::from_secs(5),
                    service.clone().relay(make_request()),
                )
                .await
                .unwrap()
                .unwrap(),
            ] {
                assert_eq!(response.status, 200);
                assert_eq!(response.body, expected);
                assert!(room.relay_jobs.snapshot().is_empty());
                assert!(service.relay_jobs.snapshot().is_empty());
            }
        }
        task.await.unwrap();
        for path in ["/images/edits", "/3d/generations"] {
            let result = room
                .clone()
                .relay(request("POST", path, Some(json!({"model":"missing"}))))
                .await;
            assert!(
                result
                    .err()
                    .unwrap()
                    .downcast_ref::<super::super::ModelNotFound>()
                    .is_some()
            );
        }
        for method in ["GET", "DELETE"] {
            assert_eq!(
                room.clone()
                    .relay(request(method, "/images/edits", None))
                    .await
                    .unwrap()
                    .status,
                404
            );
        }
        for body in [
            json!({}),
            json!({"model":""}),
            json!({"model":23}),
            json!([]),
        ] {
            assert_eq!(
                room.clone()
                    .relay(request("POST", "/images/edits", Some(body)))
                    .await
                    .unwrap()
                    .status,
                400
            );
        }
    }

    #[tokio::test]
    async fn room_voices_use_accepted_advertisements_and_remove_departed_peers() {
        let _guard = crate::authz::TEST_LOCK.lock().await;
        let service = service(vec![]);
        let send: super::super::SendFn = Arc::new(|_, _| {});
        let room = room(send);
        service
            .rooms
            .write()
            .unwrap()
            .insert("test".into(), room.clone());
        let rt = tokio::runtime::Handle::current();
        for (peer, service_tag, voices) in [
            ("a", "tts", vec!["z", "a"]),
            ("b", "tts", vec!["a", "b"]),
            ("c", "chat", vec!["excluded"]),
        ] {
            let hello = ProtocolMessage::ProviderHello {
                model_info: None,
                models: Some(vec!["tts-model".into()]),
                services: Some(vec![service_tag.into()]),
                voices: Some(voices.into_iter().map(String::from).collect()),
            };
            service.handle_room_event(
                crate::net::EVENT_RAW,
                "test",
                peer.into(),
                &protocol::encode(&hello),
                &rt,
            );
        }
        let voices = value(
            room.clone()
                .relay(request("GET", "/audio/voices", None))
                .await
                .unwrap(),
        );
        assert_eq!(voices["count"], 3);
        assert_eq!(voices["data"], voices["voices"]);
        assert_eq!(
            voices["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["a", "b", "z"]
        );
        service.handle_room_event(
            crate::net::EVENT_PEER_DISCONNECTED,
            "test",
            "a".into(),
            &[],
            &rt,
        );
        let voices = value(
            room.clone()
                .relay(request("GET", "/audio/voices", None))
                .await
                .unwrap(),
        );
        assert_eq!(voices["count"], 2);
        let withdrawn = ProtocolMessage::ProviderHello {
            model_info: None,
            models: Some(vec![]),
            services: Some(vec![]),
            voices: None,
        };
        service.handle_room_event(
            crate::net::EVENT_RAW,
            "test",
            "b".into(),
            &protocol::encode(&withdrawn),
            &rt,
        );
        assert!(room.relay_voices.read().unwrap().is_empty());
        assert_eq!(
            room.clone()
                .relay(request("GET", "/health", None))
                .await
                .unwrap()
                .status,
            404
        );
        assert_eq!(
            room.clone()
                .relay(request("GET", &format!("/3d/generations/{ID}"), None))
                .await
                .unwrap()
                .status,
            404
        );
        assert_eq!(
            value(
                room.relay(request("GET", "/3d/generations", None))
                    .await
                    .unwrap()
            )["data"],
            json!([])
        );
    }

    #[tokio::test]
    async fn unscoped_jobs_find_room_creations_and_respect_room_enablement() {
        use base64::Engine as _;

        let _guard = crate::authz::TEST_LOCK.lock().await;
        let service = service(vec![AiProviderConfig {
            id: "room".into(),
            base_url: "mist-network://test".into(),
            ..Default::default()
        }]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let send: super::super::SendFn = Arc::new(move |peer, message| {
            tx.send((peer.to_string(), message)).unwrap();
        });
        let room = room(send);
        service
            .rooms
            .write()
            .unwrap()
            .insert("test".into(), room.clone());
        assert!(room.consumer.handle_message(
            "provider",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: Some(vec!["3d-model".into()]),
                services: Some(vec![protocol::SERVICE_OAI.into()]),
                voices: None,
            },
        ));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let oai = room.oai.clone();
        let task = tokio::spawn(async move {
            while let Some((peer, message)) = rx.recv().await {
                let ProtocolMessage::OaiRequest {
                    id,
                    method,
                    path,
                    last,
                    ..
                } = message
                else {
                    continue;
                };
                assert_eq!(peer, "provider");
                assert!(last);
                let method = method.unwrap();
                let path = path.unwrap();
                let body = if method == "GET" && path == "/3d/generations" {
                    json!({"data":[{"id":ID,"status":"completed"}]})
                } else {
                    json!({"id":ID,"status":"completed"})
                };
                let status = if method == "POST" { 202 } else { 200 };
                recorded.lock().unwrap().push((method, path));
                oai.handle_message(
                    &peer,
                    &ProtocolMessage::OaiResponse {
                        id,
                        seq: 0,
                        last: true,
                        data: base64::engine::general_purpose::STANDARD
                            .encode(serde_json::to_vec(&body).unwrap()),
                        status: Some(status),
                        content_type: Some("application/json".into()),
                    },
                );
            }
        });
        let routes = service
            .clone()
            .api_room("test".into())
            .await
            .unwrap()
            .unwrap();
        let response = (routes.relay)(request(
            "POST",
            "/3d/generations",
            Some(json!({"model":"3d-model","image":"a"})),
        ))
        .await
        .unwrap();
        assert_eq!(response.status, 202);
        assert!(service.relay_jobs.snapshot().is_empty());
        assert_eq!(room.relay_jobs.snapshot().get(ID).unwrap(), "provider");

        for (method, suffix) in [("GET", ""), ("GET", "/content?range=0-7"), ("DELETE", "")] {
            let path = format!("/3d/generations/{ID}{suffix}");
            let response = service
                .clone()
                .relay(request(method, &path, None))
                .await
                .unwrap();
            assert_eq!(response.status, 200);
            assert_eq!(value(response)["id"], ID);
            assert_eq!(
                requests.lock().unwrap().last().unwrap(),
                &(method.into(), path)
            );
        }
        for _ in 0..2 {
            let response = service
                .clone()
                .relay(request("GET", "/3d/generations", None))
                .await
                .unwrap();
            assert_eq!(value(response)["data"][0]["id"], ID);
            // A route known at both levels must still be queried only once.
            service.relay_jobs.remember(
                &json_response(202, json!({"id":ID})),
                Route::Room {
                    room: "test".into(),
                },
            );
        }
        assert_eq!(requests.lock().unwrap().len(), 6);
        for (method, suffix) in [("GET", ""), ("GET", "/content"), ("DELETE", "")] {
            let response = service
                .clone()
                .relay(request(
                    method,
                    &format!("/3d/generations/{OTHER}{suffix}"),
                    None,
                ))
                .await
                .unwrap();
            assert_eq!(response.status, 404);
        }

        // Disable the API provider while the live room still remembers the job.
        service.relay_jobs.0.lock().unwrap().clear();
        let mut config = service.state.config();
        config.ai.providers[0].enabled = false;
        service.state.set_config(config);
        assert!(
            service
                .clone()
                .relay(request("GET", &format!("/3d/generations/{ID}"), None))
                .await
                .is_err()
        );
        let response = service
            .relay(request("GET", "/3d/generations", None))
            .await
            .unwrap();
        assert_eq!(value(response)["data"], json!([]));
        assert_eq!(requests.lock().unwrap().len(), 6);
        task.abort();
    }

    #[tokio::test]
    async fn media_jobs_use_room_discovery_and_family_bindings() {
        use base64::Engine as _;
        let _guard = crate::authz::TEST_LOCK.lock().await;
        let service = service(vec![AiProviderConfig {
            id: "room".into(),
            base_url: "mist-network://test".into(),
            models: oai_tunnel::media_kinds()
                .map(|(_, op)| format!("{op}-model"))
                .collect(),
            ..Default::default()
        }]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let room = room(Arc::new(move |peer, message| {
            tx.send((peer.to_string(), message)).unwrap();
        }));
        service
            .rooms
            .write()
            .unwrap()
            .insert("test".into(), room.clone());
        for (_, op) in oai_tunnel::media_kinds() {
            assert!(room.consumer.handle_message(
                op,
                &ProtocolMessage::ProviderHello {
                    model_info: None,
                    models: Some(vec![format!("{op}-model")]),
                    services: Some(vec![protocol::SERVICE_OAI.into()]),
                    voices: None,
                }
            ));
        }
        let oai = room.oai.clone();
        let task = tokio::spawn(async move {
            let mut calls = 0;
            while calls < 10 {
                let (peer, message) = rx.recv().await.unwrap();
                let ProtocolMessage::OaiRequest {
                    id,
                    method,
                    path,
                    last,
                    data,
                    ..
                } = message
                else {
                    continue;
                };
                assert!(last);
                let method = method.unwrap();
                let path = path.unwrap();
                let (family, op) = oai_tunnel::media_kind(&path).unwrap();
                assert_eq!(peer, op);
                let job =
                    json!({"id":"same-id","status":"completed","family":op,"url":"unchanged"});
                let (status, mime, body) = if method == "POST" {
                    assert_eq!(path, family);
                    let body: Value = serde_json::from_slice(
                        &base64::engine::general_purpose::STANDARD
                            .decode(data)
                            .unwrap(),
                    )
                    .unwrap();
                    assert_eq!(body["model"], format!("{op}-model"));
                    (201, "application/json", serde_json::to_vec(&job).unwrap())
                } else if path == family {
                    (
                        200,
                        "application/json",
                        serde_json::to_vec(&json!({"data":[job]})).unwrap(),
                    )
                } else if path == format!("{family}/same-id/content?variant=preview&range=0-2") {
                    (206, "application/octet-stream", b"abc".to_vec())
                } else {
                    assert_eq!(path, format!("{family}/same-id"));
                    (200, "application/json", serde_json::to_vec(&job).unwrap())
                };
                oai.handle_message(
                    &peer,
                    &ProtocolMessage::OaiResponse {
                        id,
                        seq: 0,
                        last: true,
                        data: base64::engine::general_purpose::STANDARD.encode(body),
                        status: Some(status),
                        content_type: Some(mime.into()),
                    },
                );
                calls += 1;
            }
        });
        for (family, op) in oai_tunnel::media_kinds() {
            let response = room
                .clone()
                .relay(request(
                    "POST",
                    family,
                    Some(json!({"model":format!("{op}-model")})),
                ))
                .await
                .unwrap();
            assert_eq!(response.status, 201);
        }
        assert_eq!(room.relay_jobs.snapshot().len(), 2);
        for (family, op) in oai_tunnel::media_kinds() {
            let path = format!("{family}/same-id");
            let list = value(
                service
                    .clone()
                    .relay(request("GET", family, None))
                    .await
                    .unwrap(),
            );
            assert_eq!(list["data"][0]["family"], op);
            assert_eq!(
                value(
                    service
                        .clone()
                        .relay(request("GET", &path, None))
                        .await
                        .unwrap()
                )["url"],
                "unchanged"
            );
            assert_eq!(
                service
                    .clone()
                    .relay(request(
                        "GET",
                        &format!("{path}/content?variant=preview&range=0-2"),
                        None
                    ))
                    .await
                    .unwrap()
                    .body,
                b"abc"
            );
            assert_eq!(
                room.clone()
                    .relay(request("GET", &format!("{path}?variant=x"), None))
                    .await
                    .unwrap()
                    .status,
                400
            );
            assert_eq!(
                service
                    .clone()
                    .relay(request("DELETE", &path, None))
                    .await
                    .unwrap()
                    .status,
                200
            );
            assert_eq!(
                service
                    .clone()
                    .relay(request("GET", &path, None))
                    .await
                    .unwrap()
                    .status,
                404
            );
        }
        assert!(room.relay_jobs.snapshot().is_empty());
        task.await.unwrap();
    }

    #[test]
    fn jobs_are_bounded_expire_and_reject_invalid_ids_and_failed_responses() {
        let jobs = Jobs::default();
        for n in 0..=JOB_LIMIT {
            jobs.remember(
                &json_response(202, json!({"id":format!("gen3d_{n:032x}")})),
                n,
            );
        }
        assert_eq!(jobs.snapshot().len(), JOB_LIMIT);
        assert!(
            !jobs
                .snapshot()
                .contains_key("gen3d_00000000000000000000000000000000")
        );
        jobs.remember(&json_response(202, json!({"id":"invalid"})), 0);
        jobs.remember(&json_response(500, json!({"id":ID})), 0);
        assert_eq!(jobs.snapshot().len(), JOB_LIMIT);
        assert!(jobs.snapshot_at(Instant::now() + JOB_TTL).is_empty());
    }

    #[tokio::test]
    async fn invalid_paths_bodies_and_unresolved_default_return_json_errors() {
        let service = service(vec![]);
        for (method, path) in [
            ("GET", "/3d/generations/gen3d_bad"),
            ("POST", "/api/ps"),
            ("DELETE", &format!("/3d/generations/{ID}/content")),
            ("GET", "/unexpected"),
            ("GET", "/images/edits"),
            ("DELETE", "/images/edits"),
        ] {
            let response = service
                .clone()
                .relay(request(method, path, None))
                .await
                .unwrap();
            assert_eq!(response.status, 404);
            assert_eq!(response.content_type, "application/json");
        }
        for path in ["/3d/generations", "/images/edits"] {
            for body in [
                json!([]),
                json!(null),
                json!({"model":23}),
                json!({}),
                json!({"model":""}),
            ] {
                assert_eq!(
                    service
                        .clone()
                        .relay(request("POST", path, Some(body)))
                        .await
                        .unwrap()
                        .status,
                    400
                );
            }
            let result = service
                .clone()
                .relay(request("POST", path, Some(json!({"model":"missing"}))))
                .await;
            assert!(
                result
                    .err()
                    .unwrap()
                    .downcast_ref::<super::super::ModelNotFound>()
                    .is_some()
            );
        }
        assert_eq!(
            service
                .clone()
                .relay(request("GET", &format!("/3d/generations/{ID}"), None))
                .await
                .unwrap()
                .status,
            404
        );
        assert_eq!(
            value(
                service
                    .relay(request("GET", "/3d/generations", None))
                    .await
                    .unwrap()
            )["data"],
            json!([])
        );
    }
}
