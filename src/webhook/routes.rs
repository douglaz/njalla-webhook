use super::{handlers::WebhookHandler, types::*};
use crate::{
    config::Config,
    error::{error_response, Error, Result},
    njalla::Client,
};
use axum::{
    extract::{DefaultBodyLimit, MatchedPath, Query, Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use std::{sync::Arc, time::Duration};
use tower_http::{timeout::TimeoutLayer, trace::TraceLayer};

pub const WEBHOOK_MEDIA_TYPE: &str = "application/external.dns.webhook+json;version=1";
const BODY_LIMIT: usize = 1024 * 1024;
const MAX_IN_FLIGHT: usize = 8;

pub fn create_routes(client: Client, config: Config) -> Router {
    let timeout = config.request_timeout;
    let separate_health = config.health_addr.is_some();
    let probes = probes(client.clone());
    let handler = Arc::new(WebhookHandler::new(client, config));
    let app = Router::new()
        .route("/", get(negotiate))
        .route("/records", get(records).post(apply))
        .route("/adjustendpoints", post(adjust))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(middleware::from_fn({
            let limit = Arc::new(tokio::sync::Semaphore::new(MAX_IN_FLIGHT));
            move |request: Request, next: Next| {
                let limit = limit.clone();
                async move {
                    let Ok(_permit) = limit.try_acquire() else {
                        return error_response(StatusCode::SERVICE_UNAVAILABLE);
                    };
                    next.run(request).await
                }
            }
        }));
    let app = if separate_health {
        app
    } else {
        app.merge(probes)
    };
    app.with_state(handler)
        .layer(TimeoutLayer::with_status_code(
            StatusCode::GATEWAY_TIMEOUT,
            timeout,
        ))
        .layer(
            TraceLayer::new_for_http().make_span_with(|request: &Request| {
                let route = request
                    .extensions()
                    .get::<MatchedPath>()
                    .map_or("unmatched", MatchedPath::as_str);
                tracing::debug_span!("webhook", route)
            }),
        )
}

pub fn health_routes(client: Client) -> Router {
    probes(client)
}

fn probes<S: Clone + Send + Sync + 'static>(client: Client) -> Router<S> {
    let readiness = Arc::new(tokio::sync::Semaphore::new(1));
    Router::new()
        .route("/healthz", get(health))
        .route(
            "/ready",
            get(move || async move {
                let _permit = readiness
                    .try_acquire()
                    .map_err(|_| Error::ServiceUnavailable)?;
                client.list_domains().await?;
                Ok::<_, Error>(Json(HealthResponse {
                    status: "ready".into(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                }))
            }),
        )
        .route_layer(TimeoutLayer::with_status_code(
            StatusCode::GATEWAY_TIMEOUT,
            Duration::from_secs(2),
        ))
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "healthy".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
    })
}

async fn negotiate(State(handler): State<Arc<WebhookHandler>>, headers: HeaderMap) -> Response {
    if !accepts_webhook(&headers) {
        return error_response(StatusCode::NOT_ACCEPTABLE);
    }
    webhook_json(
        serde_json::json!({ "include": handler.config.domain_filter.as_deref().unwrap_or_default() }),
    )
}

async fn records(
    State(handler): State<Arc<WebhookHandler>>,
    headers: HeaderMap,
    query: std::result::Result<Query<GetRecordsQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response> {
    if !accepts_webhook(&headers) {
        return Ok(error_response(StatusCode::NOT_ACCEPTABLE));
    }
    let Query(query) = query.map_err(|_| Error::InvalidRequest)?;
    handler.get_records(query).await.map(webhook_json)
}

async fn apply(State(handler): State<Arc<WebhookHandler>>, request: Request) -> Response {
    let body: ApplyChangesRequest = match read_json(request).await {
        Ok(body) => body,
        Err(status) => return error_response(status),
    };
    match handler.apply_changes(body.into_changes()).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error.into_response(),
    }
}

async fn adjust(request: Request) -> Response {
    if !accepts_webhook(request.headers()) {
        return error_response(StatusCode::NOT_ACCEPTABLE);
    }
    // Go encodes a nil endpoint slice as null.
    match read_json::<Option<Vec<Endpoint>>>(request).await {
        Ok(endpoints) => webhook_json(endpoints.unwrap_or_default()),
        Err(status) => error_response(status),
    }
}

async fn read_json<T: serde::de::DeserializeOwned>(
    request: Request,
) -> std::result::Result<T, StatusCode> {
    use axum::extract::FromRequest;
    let mut media = request.headers().get_all(header::CONTENT_TYPE).iter();
    let Some(content_type) = media
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<mime::Mime>().ok())
    else {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    };
    if media.next().is_some()
        || !(content_type.essence_str() == "application/json" || is_webhook_v1(&content_type))
    {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    Json::<T>::from_request(request, &())
        .await
        .map(|Json(value)| value)
        .map_err(|rejection| rejection.status())
}

fn webhook_json<T: serde::Serialize>(value: T) -> Response {
    ([(header::CONTENT_TYPE, WEBHOOK_MEDIA_TYPE)], Json(value)).into_response()
}

fn is_webhook_v1(media: &mime::Mime) -> bool {
    media.essence_str() == "application/external.dns.webhook+json"
        && media
            .get_param("version")
            .is_some_and(|version| version == "1")
}

fn accepts_webhook(headers: &HeaderMap) -> bool {
    let media = headers.get_all(header::ACCEPT);
    if media.iter().next().is_none() {
        return true;
    }
    // A specific range takes precedence over a wildcard, including q=0.
    media
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|value| value.trim().parse::<mime::Mime>().ok())
        .filter_map(|value| {
            let specificity = match value.essence_str() {
                "*/*" => 0,
                "application/*" => 1,
                _ if is_webhook_v1(&value) => 3,
                "application/external.dns.webhook+json" if value.get_param("version").is_none() => {
                    2
                }
                _ => return None,
            };
            let quality = match value.get_param("q") {
                Some(q) => q
                    .as_str()
                    .parse::<f32>()
                    .ok()
                    .filter(|q| (0.0..=1.0).contains(q))?,
                None => 1.0,
            };
            Some((specificity, quality))
        })
        .max_by(|left, right| left.0.cmp(&right.0).then(left.1.total_cmp(&right.1)))
        .is_some_and(|(_, quality)| quality > 0.0)
}
