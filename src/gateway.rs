//! Customer inference routes. Authorization and usage are owned by Platform;
//! authority and engine origins require numeric loopback or an explicitly allowed host.
use std::{
    collections::{hash_map::RandomState, HashMap},
    hash::BuildHasher,
    net::IpAddr,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use actix_web::{
    body::BoxBody,
    dev::{forward_ready, Service, ServiceRequest, ServiceResponse, Transform},
    http::{header, Method, StatusCode},
    web, Error, HttpRequest, HttpResponse,
};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const MAX_RESPONSE: usize = 1_000_000;
const MAX_PROMPT: usize = 8_000;

pub struct Gateway {
    config: Option<Config>,
    permits: Arc<Semaphore>,
    key_limits: KeyLimits,
}

#[derive(Default)]
struct KeyLimits {
    hash: RandomState,
    active: Mutex<HashMap<u64, Weak<Semaphore>>>,
}

impl KeyLimits {
    fn try_acquire(&self, key: &str) -> Option<OwnedSemaphorePermit> {
        let id = self.hash.hash_one(key);
        let mut active = self.active.lock().ok()?;
        active.retain(|_, weak| weak.strong_count() > 0);
        let semaphore = active.get(&id).and_then(Weak::upgrade).unwrap_or_else(|| {
            let semaphore = Arc::new(Semaphore::new(2));
            active.insert(id, Arc::downgrade(&semaphore));
            semaphore
        });
        semaphore.try_acquire_owned().ok()
    }
}

struct Config {
    authority: Url,
    allowed_hosts: Vec<String>,
    token: String,
    client: Client,
}

impl Config {
    /// A call to the Platform: our token, and the ID of the request being answered.
    fn platform(&self, call: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        crate::http::with_request_id(call.header("X-Ekido-Inference-Token", &self.token))
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Message {
    role: String,
    content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Predict {
    inputs: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Chat {
    model: String,
    messages: Vec<Message>,
    max_tokens: Option<u32>,
    temperature: Option<f64>,
    stream: Option<bool>,
}

#[derive(Deserialize)]
struct Reservation {
    reservation_id: String,
    engine_url: String,
    engine_model: String,
}

struct Completed {
    outputs: Vec<String>,
    input: u64,
    output: u64,
    elapsed: u64,
    finish_reason: Option<String>,
}

impl Gateway {
    pub fn from_env() -> Self {
        let config = (|| {
            let hosts = std::env::var_os("EKIDO_INFERENCE_ALLOWED_HOSTS").unwrap_or_default();
            let allowed_hosts = parse_hosts(hosts.to_str()?)?;
            let authority = allowed_origin(
                &std::env::var("EKIDO_INFERENCE_AUTHORITY_URL").ok()?,
                &allowed_hosts,
            )?;
            let token = std::env::var("EKIDO_INFERENCE_INTERNAL_TOKEN").ok()?;
            if token.len() < 32 || !token.is_ascii() || token.bytes().any(|b| b.is_ascii_control())
            {
                return None;
            }
            let client = Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(120))
                .build()
                .ok()?;
            Some(Config {
                authority,
                allowed_hosts,
                token,
                client,
            })
        })();
        Self {
            config,
            permits: Arc::new(Semaphore::new(8)),
            key_limits: KeyLimits::default(),
        }
    }

    pub async fn ready(&self) -> bool {
        let Some(cfg) = self.config.as_ref() else {
            return false;
        };
        let Ok(url) = cfg.authority.join("/internal/inference/ready") else {
            return false;
        };
        let Ok(response) = cfg
            .platform(cfg.client.get(url))
            .timeout(Duration::from_secs(2))
            .send()
            .await
        else {
            return false;
        };
        if !response.status().is_success() {
            return false;
        }
        let Ok(value) = read_json(response).await else {
            return false;
        };
        let Some(engines) = value.get("engines").and_then(Value::as_array) else {
            return false;
        };
        // Bound both the number and total time spent on health checks.
        for engine in engines.iter().take(4) {
            let Some(origin) = engine
                .as_str()
                .and_then(|s| allowed_origin(s, &cfg.allowed_hosts))
            else {
                continue;
            };
            let Ok(url) = origin.join("/health") else {
                continue;
            };
            let Ok(response) = cfg
                .client
                .get(url)
                .timeout(Duration::from_secs(2))
                .send()
                .await
            else {
                continue;
            };
            if !response.status().is_success() {
                continue;
            }
            if let Ok(body) = read_json(response).await {
                if body.get("status").and_then(Value::as_str) == Some("ok") {
                    return true;
                }
            }
        }
        false
    }
}

fn parse_hosts(value: &str) -> Option<Vec<String>> {
    if value.is_empty() {
        return Some(Vec::new());
    }
    let mut hosts = Vec::new();
    for host in value.split(',').map(str::trim) {
        if host.len() > 253
            || host.split('.').any(|label| {
                label.is_empty()
                    || label.len() > 63
                    || label.starts_with('-')
                    || label.ends_with('-')
                    || !label
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            })
        {
            return None;
        }
        // URL parsing also recognizes abbreviated, hexadecimal and octal IP literals.
        let url = Url::parse(&format!("http://{host}")).ok()?;
        if url.domain()? != host {
            return None;
        }
        hosts.push(host.to_owned());
    }
    Some(hosts)
}

fn allowed_origin(value: &str, allowed_hosts: &[String]) -> Option<Url> {
    let parsed = Url::parse(value).ok()?;
    let host = parsed.host_str()?;
    let loopback = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    // Compare the original spelling too: URL parsing normalizes case, escapes and dot segments.
    if !loopback
        && (!allowed_hosts.iter().any(|name| name == host)
            || value.strip_suffix('/').unwrap_or(value) != parsed.as_str().trim_end_matches('/'))
    {
        return None;
    }
    if parsed.scheme() != "http"
        || parsed.port().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    Some(parsed)
}

fn failure(status: StatusCode, code: &'static str, detail: &'static str) -> Box<HttpResponse> {
    Box::new(HttpResponse::build(status).json(json!({"error": code, "detail": detail})))
}

fn api_key(req: &HttpRequest) -> Option<&str> {
    let value = req.headers().get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, key) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer")
        || key.len() > 160
        || !(key.starts_with("ek_test_") || key.starts_with("ek_live_"))
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(key)
}

fn valid_model_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 120
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

async fn read_json(mut response: reqwest::Response) -> Result<Value, ()> {
    if response
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE as u64)
    {
        return Err(());
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if data.len().saturating_add(chunk.len()) > MAX_RESPONSE {
            return Err(());
        }
        data.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&data).map_err(|_| ())
}

async fn reserve(cfg: &Config, key: &str, model: &str) -> Result<Reservation, Box<HttpResponse>> {
    let url = cfg
        .authority
        .join("/internal/inference/reserve")
        .map_err(|_| {
            failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "UNAVAILABLE",
                "Inference is unavailable.",
            )
        })?;
    let response = cfg
        .platform(cfg.client.post(url))
        .json(&json!({"api_key": key, "model_id": model}))
        .send()
        .await
        .map_err(|_| {
            failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "UNAVAILABLE",
                "Inference is unavailable.",
            )
        })?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(match status {
            401 => failure(
                StatusCode::UNAUTHORIZED,
                "INVALID_KEY",
                "Invalid or revoked API key.",
            ),
            403 => failure(
                StatusCode::FORBIDDEN,
                "FORBIDDEN",
                "API key needs models.predict.",
            ),
            404 => failure(StatusCode::NOT_FOUND, "NOT_FOUND", "No such model."),
            429 => failure(
                StatusCode::TOO_MANY_REQUESTS,
                "RATE_LIMITED",
                "Too many requests.",
            ),
            _ => failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "UNAVAILABLE",
                "Inference is unavailable.",
            ),
        });
    }
    let value = read_json(response).await.map_err(|_| {
        failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "UNAVAILABLE",
            "Inference is unavailable.",
        )
    })?;
    let result: Reservation = serde_json::from_value(value).map_err(|_| {
        failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "UNAVAILABLE",
            "Inference is unavailable.",
        )
    })?;
    if uuid::Uuid::parse_str(&result.reservation_id).is_err()
        || allowed_origin(&result.engine_url, &cfg.allowed_hosts).is_none()
        || result.engine_model.is_empty()
        || result.engine_model.len() > 200
    {
        return Err(failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "UNAVAILABLE",
            "Inference is unavailable.",
        ));
    }
    Ok(result)
}

async fn finalize(
    cfg: &Config,
    id: &str,
    ok: bool,
    input: Option<u64>,
    output: Option<u64>,
    elapsed: u64,
) -> bool {
    let Ok(url) = cfg
        .authority
        .join(&format!("/internal/inference/usage/{id}"))
    else {
        return false;
    };
    match cfg
        .platform(cfg.client.post(url))
        .json(
            &json!({"status": if ok { "ok" } else { "error" }, "input_tokens": input,
                      "output_tokens": output, "latency_ms": elapsed.min(i32::MAX as u64)}),
        )
        .send()
        .await
    {
        Ok(response) => response.status().is_success(),
        Err(_) => false,
    }
}

async fn cancel_reservations(cfg: &Config, reservations: &[Reservation]) -> bool {
    let mut all_recorded = true;
    for reservation in reservations {
        if !finalize(cfg, &reservation.reservation_id, false, None, None, 0).await {
            all_recorded = false;
        }
    }
    all_recorded
}

async fn finalize_batch(
    cfg: &Config,
    reservations: &[Reservation],
    usage: &[(u64, u64, u64)],
) -> bool {
    if reservations.len() != usage.len() || reservations.is_empty() {
        return false;
    }
    let Ok(url) = cfg.authority.join("/internal/inference/usage-batch") else {
        return false;
    };
    let items: Vec<Value> = reservations
        .iter()
        .zip(usage)
        .map(|(reservation, (input, output, latency))| {
            json!({"reservation_id": reservation.reservation_id, "input_tokens": input,
               "output_tokens": output, "latency_ms": latency})
        })
        .collect();
    // Exact replays are idempotent at the authority; retry once after a lost
    // response or server error, without re-running any model generation.
    for _ in 0..2 {
        match cfg
            .platform(cfg.client.post(url.clone()))
            .json(&json!({"items": items}))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => return true,
            Ok(response) if response.status().is_client_error() => return false,
            _ => {}
        }
    }
    false
}

async fn generate(
    cfg: &Config,
    reservation: &Reservation,
    messages: &[Message],
    max_tokens: u32,
    temperature: f64,
) -> Result<(String, u64, u64, Option<String>), ()> {
    let url = allowed_origin(&reservation.engine_url, &cfg.allowed_hosts)
        .ok_or(())?
        .join("/v1/chat/completions")
        .map_err(|_| ())?;
    let response = cfg
        .client
        .post(url)
        .json(
            &json!({"model": reservation.engine_model, "messages": messages,
        "max_tokens": max_tokens, "temperature": temperature, "stream": false}),
        )
        .send()
        .await
        .map_err(|_| ())?;
    if !response.status().is_success() {
        return Err(());
    }
    let value = read_json(response).await?;
    let content = value
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .ok_or(())?;
    let input = value
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_u64)
        .filter(|v| *v <= i32::MAX as u64)
        .ok_or(())?;
    let output = value
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .filter(|v| *v <= i32::MAX as u64)
        .ok_or(())?;
    let finish_reason = value
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .filter(|v| matches!(*v, "stop" | "length" | "content_filter"))
        .map(str::to_owned);
    Ok((content.to_owned(), input, output, finish_reason))
}

async fn execute(
    req: &HttpRequest,
    gateway: &Gateway,
    model: &str,
    batches: Vec<Vec<Message>>,
    max_tokens: u32,
    temperature: f64,
) -> Result<Completed, Box<HttpResponse>> {
    let Some(key) = api_key(req) else {
        return Err(failure(
            StatusCode::UNAUTHORIZED,
            "INVALID_KEY",
            "Send a valid API key.",
        ));
    };
    let Some(cfg) = gateway.config.as_ref() else {
        return Err(failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "UNAVAILABLE",
            "Inference is not configured.",
        ));
    };
    let Ok(_permit) = gateway.permits.clone().try_acquire_owned() else {
        return Err(failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "BUSY",
            "Inference is busy. Try again.",
        ));
    };
    let Some(_key_permit) = gateway.key_limits.try_acquire(key) else {
        return Err(failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "BUSY",
            "Inference is busy. Try again.",
        ));
    };
    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    let mut reservations = Vec::with_capacity(batches.len());
    for _ in &batches {
        match reserve(cfg, key, model).await {
            Ok(reservation) => reservations.push(reservation),
            Err(response) => {
                if !cancel_reservations(cfg, &reservations).await {
                    return Err(failure(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "USAGE_UNAVAILABLE",
                        "Usage could not be recorded.",
                    ));
                }
                return Err(response);
            }
        }
    }
    let (mut outputs, mut input, mut output, mut finish_reason) = (Vec::new(), 0_u64, 0_u64, None);
    let mut pending_usage = Vec::with_capacity(reservations.len());
    for (messages, reservation) in batches.iter().zip(&reservations) {
        let call_started = Instant::now();
        match tokio::time::timeout_at(
            deadline,
            generate(cfg, reservation, messages, max_tokens, temperature),
        )
        .await
        {
            Ok(Ok((text, a, b, reason)))
                if input + a <= i32::MAX as u64 && output + b <= i32::MAX as u64 =>
            {
                pending_usage.push((
                    a,
                    b,
                    call_started.elapsed().as_millis().min(i32::MAX as u128) as u64,
                ));
                outputs.push(text);
                input += a;
                output += b;
                finish_reason = reason;
            }
            _ => {
                if !cancel_reservations(cfg, &reservations).await {
                    return Err(failure(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "USAGE_UNAVAILABLE",
                        "Usage could not be recorded.",
                    ));
                }
                return Err(failure(
                    StatusCode::BAD_GATEWAY,
                    "ENGINE_ERROR",
                    "Model inference failed.",
                ));
            }
        }
    }
    // Commit all successful usage in one authority transaction only after all
    // inputs generated. An ambiguous network failure may still require reconciliation.
    if !finalize_batch(cfg, &reservations, &pending_usage).await {
        cancel_reservations(cfg, &reservations).await;
        return Err(failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "USAGE_UNAVAILABLE",
            "Usage could not be recorded.",
        ));
    }
    let elapsed = started.elapsed().as_millis().min(i32::MAX as u128) as u64;
    Ok(Completed {
        outputs,
        input,
        output,
        elapsed,
        finish_reason,
    })
}

async fn predict(
    req: HttpRequest,
    gateway: web::Data<Gateway>,
    model: web::Path<String>,
    body: web::Json<Predict>,
) -> HttpResponse {
    if !valid_model_id(&model)
        || body.inputs.is_empty()
        || body.inputs.len() > 32
        || body
            .inputs
            .iter()
            .any(|v| v.is_empty() || v.len() > MAX_PROMPT)
    {
        return *failure(
            StatusCode::BAD_REQUEST,
            "INVALID_INPUT",
            "Supply 1 to 32 non-empty inputs of at most 8000 bytes.",
        );
    }
    let batches = body
        .inputs
        .iter()
        .map(|text| {
            vec![Message {
                role: "user".into(),
                content: text.clone(),
            }]
        })
        .collect();
    match execute(&req, &gateway, &model, batches, 128, 0.0).await {
        Ok(done) => HttpResponse::Ok()
            .insert_header((header::CACHE_CONTROL, "no-store"))
            .json(
                json!({"outputs": done.outputs, "usage": {"input_tokens": done.input,
                         "output_tokens": done.output, "latency_ms": done.elapsed}}),
            ),
        Err(response) => *response,
    }
}

async fn chat(
    req: HttpRequest,
    gateway: web::Data<Gateway>,
    body: web::Json<Chat>,
) -> HttpResponse {
    let max_tokens = body.max_tokens.unwrap_or(128);
    let temperature = body.temperature.unwrap_or(0.0);
    if !valid_model_id(&body.model)
        || body.stream.unwrap_or(false)
        || body.messages.is_empty()
        || body.messages.len() > 32
        || max_tokens == 0
        || max_tokens > 1024
        || !temperature.is_finite()
        || !(0.0..=2.0).contains(&temperature)
        || body.messages.iter().any(|m| {
            !matches!(m.role.as_str(), "system" | "user" | "assistant")
                || m.content.is_empty()
                || m.content.len() > MAX_PROMPT
        })
        || body.messages.iter().map(|m| m.content.len()).sum::<usize>() > 64_000
    {
        return *failure(
            StatusCode::BAD_REQUEST,
            "INVALID_INPUT",
            "Invalid chat request.",
        );
    }
    match execute(&req, &gateway, &body.model, vec![body.messages.clone()], max_tokens, temperature).await {
        Ok(done) => HttpResponse::Ok().insert_header((header::CACHE_CONTROL, "no-store"))
            .json(json!({"id": format!("chatcmpl-{}", uuid::Uuid::new_v4()), "object": "chat.completion",
                "created": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
                "model": body.model, "choices": [{"index": 0, "message": {"role": "assistant",
                "content": done.outputs[0]}, "finish_reason": done.finish_reason}],
                "usage": {"prompt_tokens": done.input, "completion_tokens": done.output,
                          "total_tokens": done.input + done.output}})),
        Err(response) => *response,
    }
}

/// CORS for the customer routes. A customer's own web app calls these routes
/// from a browser on another origin, so preflights are answered here and every
/// response — refusals included — carries `Access-Control-Allow-Origin`, or
/// the browser hides the response from the page. Authorization is the API key
/// in `Authorization`, never a cookie, so any origin is allowed and
/// credentials are never allowed back.
pub struct Cors;

fn preflight(req: &ServiceRequest) -> HttpResponse {
    let requested = req
        .headers()
        .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty() && value.len() <= 256)
        .unwrap_or("authorization, content-type");
    HttpResponse::NoContent()
        .insert_header((header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"))
        .insert_header((header::ACCESS_CONTROL_ALLOW_METHODS, "POST, OPTIONS"))
        .insert_header((header::ACCESS_CONTROL_ALLOW_HEADERS, requested))
        .insert_header((header::ACCESS_CONTROL_MAX_AGE, "600"))
        .finish()
}

impl<S, B> Transform<S, ServiceRequest> for Cors
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: actix_web::body::MessageBody + 'static,
{
    type Response = ServiceResponse<BoxBody>;
    type Error = Error;
    type Transform = CorsMiddleware<S>;
    type InitError = ();
    type Future = std::future::Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        std::future::ready(Ok(CorsMiddleware {
            service: std::rc::Rc::new(service),
        }))
    }
}

pub struct CorsMiddleware<S> {
    service: std::rc::Rc<S>,
}

impl<S, B> Service<ServiceRequest> for CorsMiddleware<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: actix_web::body::MessageBody + 'static,
{
    type Response = ServiceResponse<BoxBody>;
    type Error = Error;
    type Future =
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>>>>;

    forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        if req.method() == Method::OPTIONS {
            let response = preflight(&req);
            return Box::pin(async move { Ok(req.into_response(response)) });
        }
        let service = self.service.clone();
        Box::pin(async move {
            let mut response = service.call(req).await?;
            response.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                header::HeaderValue::from_static("*"),
            );
            Ok(response.map_into_boxed_body())
        })
    }
}

pub fn routes(cfg: &mut web::ServiceConfig) {
    cfg.app_data(web::JsonConfig::default().limit(262_144))
        .service(
            web::scope("/v1")
                .wrap(Cors)
                .route("/models/{model_id}/predict", web::post().to(predict))
                .route("/chat/completions", web::post().to(chat)),
        );
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{test, App, HttpServer};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct MockState {
        calls: AtomicUsize,
        reserved: AtomicUsize,
        reservation_limit: AtomicUsize,
        metered: AtomicUsize,
        cancelled: AtomicUsize,
        fail_usage: AtomicBool,
        fail_after: AtomicUsize,
        partial_input: AtomicUsize,
        success_before_all_generated: AtomicBool,
        error_with_tokens: AtomicBool,
        batch_calls: AtomicUsize,
        batch_failures: AtomicUsize,
        request_ids: std::sync::Mutex<Vec<(String, Option<String>)>>,
    }

    async fn mock_reserve(
        req: HttpRequest,
        state: web::Data<Arc<MockState>>,
        body: web::Json<Value>,
    ) -> HttpResponse {
        if req
            .headers()
            .get("X-Ekido-Inference-Token")
            .and_then(|h| h.to_str().ok())
            != Some("internal-test-token-12345678901234567890")
        {
            return HttpResponse::Unauthorized().finish();
        }
        if body["api_key"] == "ek_test_wrong" {
            return HttpResponse::Unauthorized().finish();
        }
        if state.reserved.fetch_add(1, Ordering::SeqCst)
            >= state.reservation_limit.load(Ordering::SeqCst)
        {
            return HttpResponse::TooManyRequests().finish();
        }
        HttpResponse::Ok().json(json!({"reservation_id": uuid::Uuid::new_v4().to_string(),
            "engine_url": format!("http://{}", req.connection_info().host()), "engine_model": "local"}))
    }

    async fn mock_ready(req: HttpRequest) -> HttpResponse {
        if req
            .headers()
            .get("X-Ekido-Inference-Token")
            .and_then(|h| h.to_str().ok())
            != Some("internal-test-token-12345678901234567890")
        {
            return HttpResponse::Unauthorized().finish();
        }
        HttpResponse::Ok()
            .json(json!({"engines": [format!("http://{}", req.connection_info().host())]}))
    }

    async fn mock_health() -> HttpResponse {
        HttpResponse::Ok().json(json!({"status": "ok"}))
    }

    async fn mock_usage(state: web::Data<Arc<MockState>>, body: web::Json<Value>) -> HttpResponse {
        if state.fail_usage.load(Ordering::SeqCst) {
            return HttpResponse::ServiceUnavailable().finish();
        }
        if body["status"] == "ok" {
            if state.calls.load(Ordering::SeqCst) < state.reserved.load(Ordering::SeqCst) {
                state
                    .success_before_all_generated
                    .store(true, Ordering::SeqCst);
            }
            state.metered.fetch_add(1, Ordering::SeqCst);
        }
        if body["status"] == "error" {
            if !body["input_tokens"].is_null() || !body["output_tokens"].is_null() {
                state.error_with_tokens.store(true, Ordering::SeqCst);
            }
            state.cancelled.fetch_add(1, Ordering::SeqCst);
            state.partial_input.store(
                body["input_tokens"].as_u64().unwrap_or(0) as usize,
                Ordering::SeqCst,
            );
        }
        HttpResponse::Ok().finish()
    }

    async fn mock_batch_usage(
        req: HttpRequest,
        state: web::Data<Arc<MockState>>,
        body: web::Json<Value>,
    ) -> HttpResponse {
        if req
            .headers()
            .get("X-Ekido-Inference-Token")
            .and_then(|h| h.to_str().ok())
            != Some("internal-test-token-12345678901234567890")
        {
            return HttpResponse::Unauthorized().finish();
        }
        let attempt = state.batch_calls.fetch_add(1, Ordering::SeqCst);
        if state.fail_usage.load(Ordering::SeqCst)
            || attempt < state.batch_failures.load(Ordering::SeqCst)
        {
            return HttpResponse::ServiceUnavailable().finish();
        }
        let Some(items) = body["items"].as_array() else {
            return HttpResponse::BadRequest().finish();
        };
        if state.calls.load(Ordering::SeqCst) < state.reserved.load(Ordering::SeqCst) {
            state
                .success_before_all_generated
                .store(true, Ordering::SeqCst);
        }
        state.metered.fetch_add(items.len(), Ordering::SeqCst);
        HttpResponse::Ok().finish()
    }

    async fn mock_engine(state: web::Data<Arc<MockState>>, body: web::Json<Value>) -> HttpResponse {
        if body["model"] != "local" {
            return HttpResponse::BadRequest().finish();
        }
        let call = state.calls.fetch_add(1, Ordering::SeqCst);
        if call >= state.fail_after.load(Ordering::SeqCst) {
            return HttpResponse::BadGateway().finish();
        }
        HttpResponse::Ok().json(
            json!({"choices": [{"message": {"content": "answer"}, "finish_reason": "length"}],
                                      "usage": {"prompt_tokens": 3, "completion_tokens": 2}}),
        )
    }

    async fn setup() -> (Gateway, Arc<MockState>, actix_web::dev::ServerHandle) {
        let state = Arc::new(MockState {
            calls: AtomicUsize::new(0),
            reserved: AtomicUsize::new(0),
            reservation_limit: AtomicUsize::new(usize::MAX),
            metered: AtomicUsize::new(0),
            cancelled: AtomicUsize::new(0),
            fail_usage: AtomicBool::new(false),
            fail_after: AtomicUsize::new(usize::MAX),
            partial_input: AtomicUsize::new(0),
            success_before_all_generated: AtomicBool::new(false),
            error_with_tokens: AtomicBool::new(false),
            batch_calls: AtomicUsize::new(0),
            batch_failures: AtomicUsize::new(0),
            request_ids: Default::default(),
        });
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let app_state = state.clone();
        let server = HttpServer::new(move || {
            App::new()
                .app_data(web::Data::new(app_state.clone()))
                .wrap_fn({
                    let state = app_state.clone();
                    move |req, service| {
                        let id = req.headers().get(crate::http::REQUEST_ID);
                        state.request_ids.lock().unwrap().push((
                            req.path().to_owned(),
                            id.map(|v| v.to_str().unwrap().to_owned()),
                        ));
                        actix_web::dev::Service::call(service, req)
                    }
                })
                .route("/internal/inference/reserve", web::post().to(mock_reserve))
                .route("/internal/inference/ready", web::get().to(mock_ready))
                .route("/internal/inference/usage/{id}", web::post().to(mock_usage))
                .route(
                    "/internal/inference/usage-batch",
                    web::post().to(mock_batch_usage),
                )
                .route("/health", web::get().to(mock_health))
                .route("/v1/chat/completions", web::post().to(mock_engine))
        })
        .listen(listener)
        .unwrap()
        .run();
        let handle = server.handle();
        actix_web::rt::spawn(server);
        let config = Config {
            authority: allowed_origin(&format!("http://{addr}"), &[]).unwrap(),
            allowed_hosts: Vec::new(),
            token: "internal-test-token-12345678901234567890".into(),
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
        };
        (
            Gateway {
                config: Some(config),
                permits: Arc::new(Semaphore::new(2)),
                key_limits: KeyLimits::default(),
            },
            state,
            handle,
        )
    }

    #[actix_web::test]
    async fn predict_and_chat_are_authorized_and_metered() {
        let (gateway, state, handle) = setup().await;
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(gateway))
                .configure(routes),
        )
        .await;
        let denied = test::TestRequest::post()
            .uri("/v1/models/model1/predict")
            .set_json(json!({"inputs": ["hello"]}))
            .to_request();
        assert_eq!(
            test::call_service(&app, denied).await.status(),
            StatusCode::UNAUTHORIZED
        );
        let request = test::TestRequest::post()
            .uri("/v1/models/model1/predict")
            .insert_header((header::AUTHORIZATION, "Bearer ek_test_valid"))
            .set_json(json!({"inputs": ["one", "two"]}))
            .to_request();
        let response = test::call_service(&app, request).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = test::read_body_json(response).await;
        assert_eq!(body["outputs"], json!(["answer", "answer"]));
        assert_eq!(body["usage"]["input_tokens"], 6);
        assert_eq!(state.calls.load(Ordering::SeqCst), 2);
        assert_eq!(state.reserved.load(Ordering::SeqCst), 2);
        assert_eq!(state.metered.load(Ordering::SeqCst), 2);
        assert!(!state.success_before_all_generated.load(Ordering::SeqCst));
        let request = test::TestRequest::post()
            .uri("/v1/chat/completions")
            .insert_header((header::AUTHORIZATION, "Bearer ek_test_valid"))
            .set_json(json!({"model": "model1", "messages": [{"role": "user", "content": "hi"}]}))
            .to_request();
        let response = test::call_service(&app, request).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = test::read_body_json(response).await;
        assert_eq!(body["choices"][0]["message"]["content"], "answer");
        assert_eq!(body["choices"][0]["finish_reason"], "length");
        assert_eq!(body["usage"]["total_tokens"], 5);
        handle.stop(false).await;
    }

    #[actix_web::test]
    async fn the_request_id_goes_to_the_platform_but_not_to_the_engine() {
        let (gateway, state, handle) = setup().await;
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(gateway))
                .wrap(crate::http::RequestId)
                .configure(routes),
        )
        .await;
        let call = |id: &'static str| {
            test::TestRequest::post()
                .uri("/v1/models/model1/predict")
                .insert_header((header::AUTHORIZATION, "Bearer ek_test_valid"))
                .insert_header((crate::http::REQUEST_ID, id))
                .set_json(json!({"inputs": ["one"]}))
                .to_request()
        };
        // Two at the same time: each must keep its own ID.
        let (first, second) = tokio::join!(
            test::call_service(&app, call("trace-1")),
            test::call_service(&app, call("trace-2"))
        );
        for (response, id) in [(first, "trace-1"), (second, "trace-2")] {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers().get(crate::http::REQUEST_ID).unwrap(), id);
        }
        // A failed usage report is cancelled one by one: those calls carry the ID too.
        state.fail_usage.store(true, Ordering::SeqCst);
        let response = test::call_service(&app, call("trace-3")).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let seen = state.request_ids.lock().unwrap().clone();
        let calls = |path: &str, id: &str| {
            seen.iter()
                .filter(|(p, i)| p.starts_with(path) && i.as_deref() == Some(id))
                .count()
        };
        for id in ["trace-1", "trace-2", "trace-3"] {
            assert_eq!(calls("/internal/inference/reserve", id), 1);
            assert!(calls("/internal/inference/usage", id) >= 1);
        }
        let engine: Vec<_> = seen
            .iter()
            .filter(|(path, _)| path == "/v1/chat/completions")
            .collect();
        assert_eq!(engine.len(), 3);
        assert!(engine.iter().all(|(_, id)| id.is_none()));
        assert!(seen
            .iter()
            .all(|(path, id)| path == "/v1/chat/completions" || id.is_some()));
        handle.stop(false).await;
    }

    #[actix_web::test]
    async fn denied_key_and_unrecorded_usage_never_return_model_output() {
        let (gateway, state, handle) = setup().await;
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(gateway))
                .configure(routes),
        )
        .await;
        let request = test::TestRequest::post()
            .uri("/v1/models/model1/predict")
            .insert_header((header::AUTHORIZATION, "Bearer ek_test_wrong"))
            .set_json(json!({"inputs": ["secret"]}))
            .to_request();
        assert_eq!(
            test::call_service(&app, request).await.status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(state.calls.load(Ordering::SeqCst), 0);
        state.fail_usage.store(true, Ordering::SeqCst);
        let request = test::TestRequest::post()
            .uri("/v1/models/model1/predict")
            .insert_header((header::AUTHORIZATION, "Bearer ek_test_valid"))
            .set_json(json!({"inputs": ["secret"]}))
            .to_request();
        let response = test::call_service(&app, request).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = test::read_body(response).await;
        assert!(!String::from_utf8_lossy(&body).contains("answer"));
        handle.stop(false).await;
    }

    #[actix_web::test]
    async fn default_origins_are_numeric_loopback_only() {
        assert!(allowed_origin("http://127.0.0.1:9000", &[]).is_some());
        assert!(allowed_origin("http://[::1]:9000", &[]).is_some());
        for url in [
            "http://example.com:9000",
            "http://127.0.0.1:9000/path",
            "https://127.0.0.1:9000",
            "http://user@127.0.0.1:9000",
        ] {
            assert!(allowed_origin(url, &[]).is_none());
        }
    }

    #[actix_web::test]
    async fn named_origins_require_an_exact_match() {
        let hosts = parse_hosts("ekido-platform, engine.svc").unwrap();
        assert!(allowed_origin("http://ekido-platform:8010", &hosts).is_some());
        assert!(allowed_origin("http://engine.svc:9000/", &hosts).is_some());
        for url in [
            "http://other:8010",
            "http://ekido-platform.evil.com:8010",
            "http://evil-ekido-platform:8010",
            "http://192.0.2.1:8010",
            "http://[2001:db8::1]:8010",
            "http://user@ekido-platform:8010",
            "http://@ekido-platform:8010",
            "http://ekido-platform:8010/path",
            "http://ekido-platform:8010/..",
            "http://Ekido-platform:8010",
            "http://ekido-platform.:8010",
            "http://ekido-platform",
            "https://ekido-platform:8010",
            "http://ekido-platform:8010?",
            "http://ekido-platform:8010#fragment",
        ] {
            assert!(allowed_origin(url, &hosts).is_none(), "{url}");
        }
        assert!(parse_hosts("").unwrap().is_empty());
        for bad in [
            "*.svc",
            "host:80",
            "Host",
            "host.",
            "192.0.2.1",
            "::1",
            "127.1",
            "0x7f000001",
            "",
            "-host",
        ] {
            assert!(parse_hosts(&format!("ok,{bad}")).is_none(), "{bad}");
        }
    }

    #[actix_web::test]
    async fn failed_second_input_cancels_all_batch_usage() {
        let (gateway, state, handle) = setup().await;
        state.fail_after.store(1, Ordering::SeqCst);
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(gateway))
                .configure(routes),
        )
        .await;
        let request = test::TestRequest::post()
            .uri("/v1/models/model1/predict")
            .insert_header((header::AUTHORIZATION, "Bearer ek_test_valid"))
            .set_json(json!({"inputs": ["one", "two", "three"]}))
            .to_request();
        let response = test::call_service(&app, request).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = test::read_body(response).await;
        assert!(!String::from_utf8_lossy(&body).contains("answer"));
        assert_eq!(state.calls.load(Ordering::SeqCst), 2);
        assert_eq!(state.reserved.load(Ordering::SeqCst), 3);
        assert_eq!(state.metered.load(Ordering::SeqCst), 0);
        assert_eq!(state.cancelled.load(Ordering::SeqCst), 3);
        assert!(!state.error_with_tokens.load(Ordering::SeqCst));
        assert_eq!(state.partial_input.load(Ordering::SeqCst), 0);
        handle.stop(false).await;
    }

    #[actix_web::test]
    async fn batch_authority_failure_cancels_all_and_returns_no_output() {
        let (gateway, state, handle) = setup().await;
        state.batch_failures.store(2, Ordering::SeqCst);
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(gateway))
                .configure(routes),
        )
        .await;
        let request = test::TestRequest::post()
            .uri("/v1/models/model1/predict")
            .insert_header((header::AUTHORIZATION, "Bearer ek_test_valid"))
            .set_json(json!({"inputs": ["one", "two", "three"]}))
            .to_request();
        let response = test::call_service(&app, request).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!String::from_utf8_lossy(&test::read_body(response).await).contains("answer"));
        assert_eq!(state.calls.load(Ordering::SeqCst), 3);
        assert_eq!(state.batch_calls.load(Ordering::SeqCst), 2);
        assert_eq!(state.metered.load(Ordering::SeqCst), 0);
        assert_eq!(state.cancelled.load(Ordering::SeqCst), 3);
        handle.stop(false).await;
    }

    #[actix_web::test]
    async fn batch_authority_retry_does_not_regenerate_inputs() {
        let (gateway, state, handle) = setup().await;
        state.batch_failures.store(1, Ordering::SeqCst);
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(gateway))
                .configure(routes),
        )
        .await;
        let request = test::TestRequest::post()
            .uri("/v1/models/model1/predict")
            .insert_header((header::AUTHORIZATION, "Bearer ek_test_valid"))
            .set_json(json!({"inputs": ["one", "two"]}))
            .to_request();
        assert_eq!(
            test::call_service(&app, request).await.status(),
            StatusCode::OK
        );
        assert_eq!(state.calls.load(Ordering::SeqCst), 2);
        assert_eq!(state.batch_calls.load(Ordering::SeqCst), 2);
        assert_eq!(state.metered.load(Ordering::SeqCst), 2);
        assert_eq!(state.cancelled.load(Ordering::SeqCst), 0);
        handle.stop(false).await;
    }

    #[actix_web::test]
    async fn failed_batch_cleanup_never_returns_partial_output() {
        let (gateway, state, handle) = setup().await;
        state.fail_after.store(1, Ordering::SeqCst);
        state.fail_usage.store(true, Ordering::SeqCst);
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(gateway))
                .configure(routes),
        )
        .await;
        let request = test::TestRequest::post()
            .uri("/v1/models/model1/predict")
            .insert_header((header::AUTHORIZATION, "Bearer ek_test_valid"))
            .set_json(json!({"inputs": ["one", "two", "three"]}))
            .to_request();
        let response = test::call_service(&app, request).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!String::from_utf8_lossy(&test::read_body(response).await).contains("answer"));
        assert_eq!(state.calls.load(Ordering::SeqCst), 2);
        assert_eq!(state.metered.load(Ordering::SeqCst), 0);
        handle.stop(false).await;
    }

    #[actix_web::test]
    async fn a_batch_cannot_exceed_the_authority_rate_limit() {
        let (gateway, state, handle) = setup().await;
        state.reservation_limit.store(2, Ordering::SeqCst);
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(gateway))
                .configure(routes),
        )
        .await;
        let request = test::TestRequest::post()
            .uri("/v1/models/model1/predict")
            .insert_header((header::AUTHORIZATION, "Bearer ek_test_valid"))
            .set_json(json!({"inputs": ["one", "two", "three"]}))
            .to_request();
        assert_eq!(
            test::call_service(&app, request).await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(state.calls.load(Ordering::SeqCst), 0);
        assert_eq!(state.metered.load(Ordering::SeqCst), 0);
        assert_eq!(state.cancelled.load(Ordering::SeqCst), 2);
        handle.stop(false).await;
    }

    #[actix_web::test]
    async fn unstarted_batch_reservations_are_cancelled_when_engine_fails() {
        let (gateway, state, handle) = setup().await;
        state.fail_after.store(0, Ordering::SeqCst);
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(gateway))
                .configure(routes),
        )
        .await;
        let request = test::TestRequest::post()
            .uri("/v1/models/model1/predict")
            .insert_header((header::AUTHORIZATION, "Bearer ek_test_valid"))
            .set_json(json!({"inputs": ["one", "two", "three"]}))
            .to_request();
        assert_eq!(
            test::call_service(&app, request).await.status(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(state.calls.load(Ordering::SeqCst), 1);
        assert_eq!(state.metered.load(Ordering::SeqCst), 0);
        assert_eq!(state.cancelled.load(Ordering::SeqCst), 3);
        handle.stop(false).await;
    }

    #[actix_web::test]
    async fn failed_reservation_cleanup_returns_usage_error() {
        let (gateway, state, handle) = setup().await;
        state.reservation_limit.store(1, Ordering::SeqCst);
        state.fail_usage.store(true, Ordering::SeqCst);
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(gateway))
                .configure(routes),
        )
        .await;
        let request = test::TestRequest::post()
            .uri("/v1/models/model1/predict")
            .insert_header((header::AUTHORIZATION, "Bearer ek_test_valid"))
            .set_json(json!({"inputs": ["one", "two"]}))
            .to_request();
        assert_eq!(
            test::call_service(&app, request).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(state.calls.load(Ordering::SeqCst), 0);
        assert_eq!(state.metered.load(Ordering::SeqCst), 0);
        handle.stop(false).await;
    }

    #[actix_web::test]
    async fn per_key_limit_releases_permits_and_keeps_keys_independent() {
        let limits = KeyLimits::default();
        let first = limits.try_acquire("customer-a").unwrap();
        let second = limits.try_acquire("customer-a").unwrap();
        assert!(limits.try_acquire("customer-a").is_none());
        assert!(limits.try_acquire("customer-b").is_some());
        drop(first);
        assert!(limits.try_acquire("customer-a").is_some());
        drop(second);
    }

    #[actix_web::test]
    async fn readiness_requires_a_healthy_registered_engine() {
        let (gateway, _, handle) = setup().await;
        assert!(gateway.ready().await);
        handle.stop(false).await;
        assert!(!gateway.ready().await);
    }

    #[actix_web::test]
    async fn cors_preflight_is_answered_without_a_key() {
        let (gateway, state, handle) = setup().await;
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(gateway))
                .configure(routes),
        )
        .await;
        for uri in ["/v1/models/model1/predict", "/v1/chat/completions"] {
            let request = test::TestRequest::with_uri(uri)
                .method(Method::OPTIONS)
                .insert_header((header::ORIGIN, "https://shop.example"))
                .insert_header((header::ACCESS_CONTROL_REQUEST_METHOD, "POST"))
                .insert_header((
                    header::ACCESS_CONTROL_REQUEST_HEADERS,
                    "authorization,content-type",
                ))
                .to_request();
            let response = test::call_service(&app, request).await;
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            let headers = response.headers();
            assert_eq!(
                headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
                "*"
            );
            assert!(headers
                .get(header::ACCESS_CONTROL_ALLOW_METHODS)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("POST"));
            assert!(headers
                .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("authorization"));
            assert_eq!(headers.get(header::ACCESS_CONTROL_MAX_AGE).unwrap(), "600");
            // The key travels in Authorization, not a cookie: never allow credentials.
            assert!(headers
                .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .is_none());
        }
        // A preflight never reaches the authority or an engine.
        assert_eq!(state.calls.load(Ordering::SeqCst), 0);
        assert_eq!(state.reserved.load(Ordering::SeqCst), 0);
        handle.stop(false).await;
    }

    #[actix_web::test]
    async fn cors_headers_are_on_real_and_refused_responses() {
        let (gateway, _, handle) = setup().await;
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(gateway))
                .configure(routes),
        )
        .await;
        let request = test::TestRequest::post()
            .uri("/v1/models/model1/predict")
            .insert_header((header::ORIGIN, "https://shop.example"))
            .insert_header((header::AUTHORIZATION, "Bearer ek_test_valid"))
            .set_json(json!({"inputs": ["hello"]}))
            .to_request();
        let response = test::call_service(&app, request).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "*"
        );
        // A refused key: the browser must still be able to read the refusal,
        // so the 401 carries the header too.
        let request = test::TestRequest::post()
            .uri("/v1/models/model1/predict")
            .insert_header((header::ORIGIN, "https://shop.example"))
            .insert_header((header::AUTHORIZATION, "Bearer ek_test_wrong"))
            .set_json(json!({"inputs": ["hello"]}))
            .to_request();
        let response = test::call_service(&app, request).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "*"
        );
        handle.stop(false).await;
    }
}
