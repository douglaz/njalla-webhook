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

const WEBHOOK_ESSENCE: &str = "application/external.dns.webhook+json";
pub const WEBHOOK_MEDIA_TYPE: &str = "application/external.dns.webhook+json;version=1";
const JSON_MEDIA_TYPE: &str = "application/json";
const BODY_LIMIT: usize = 1024 * 1024;
const MAX_IN_FLIGHT: usize = 8;

pub fn create_routes(client: Client, config: Config) -> Router {
    webhook_routes(Arc::new(WebhookHandler::new(client, config)))
}

pub fn webhook_routes(handler: Arc<WebhookHandler>) -> Router {
    let timeout = handler.config.request_timeout;
    let separate_health = handler.config.health_addr.is_some();
    let probes = probes(handler.client.clone());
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
    let Some(media) = response_media(&headers, false) else {
        return error_response(StatusCode::NOT_ACCEPTABLE);
    };
    negotiated_json(
        media,
        serde_json::json!({ "include": handler.config.domain_filter.as_deref().unwrap_or_default() }),
    )
}

async fn records(
    State(handler): State<Arc<WebhookHandler>>,
    headers: HeaderMap,
    query: std::result::Result<Query<GetRecordsQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response> {
    let Some(media) = response_media(&headers, true) else {
        return Ok(error_response(StatusCode::NOT_ACCEPTABLE));
    };
    let Query(query) = query.map_err(|_| Error::InvalidRequest)?;
    handler
        .get_records(query)
        .await
        .map(|records| negotiated_json(media, records))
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
    let Some(media) = response_media(request.headers(), true) else {
        return error_response(StatusCode::NOT_ACCEPTABLE);
    };
    // Go encodes a nil endpoint slice as null.
    match read_json::<Option<Vec<Endpoint>>>(request).await {
        Ok(endpoints) => negotiated_json(media, endpoints.unwrap_or_default()),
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
        || !(content_type.essence_str() == JSON_MEDIA_TYPE || is_webhook_v1(&content_type))
    {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    Json::<T>::from_request(request, &())
        .await
        .map(|Json(value)| value)
        .map_err(|rejection| rejection.status())
}

fn negotiated_json<T: serde::Serialize>(media: &'static str, value: T) -> Response {
    (
        [(header::CONTENT_TYPE, media), (header::VARY, "Accept")],
        Json(value),
    )
        .into_response()
}

fn is_webhook_v1(media: &mime::Mime) -> bool {
    media.essence_str() == WEBHOOK_ESSENCE
        && media
            .get_param("version")
            .is_some_and(|version| version == "1")
}

fn response_media(headers: &HeaderMap, plain_json: bool) -> Option<&'static str> {
    let accept = headers.get_all(header::ACCEPT);
    if accept.iter().next().is_none() {
        return Some(WEBHOOK_MEDIA_TYPE);
    }
    // A specific range takes precedence over a wildcard, including q=0.
    let mut webhook = None;
    let mut json = None;
    let ranges = accept
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(accept_ranges)
        .filter_map(|value| value.trim().parse::<mime::Mime>().ok());
    for range in ranges {
        let Some((quality, versioned)) = match_parameters(&range) else {
            continue;
        };
        let (v1_specificity, json_specificity) = match range.essence_str() {
            "*/*" => (Some(0), Some(0)),
            "application/*" => (Some(1), Some(1)),
            WEBHOOK_ESSENCE => (Some(if versioned { 3 } else { 2 }), None),
            JSON_MEDIA_TYPE => (None, Some(2)),
            _ => continue,
        };
        let v1_score = v1_specificity.map(|specificity| (specificity, quality));
        let json_score = json_specificity.map(|specificity| (specificity, quality));
        if v1_score > webhook {
            webhook = v1_score;
        }
        if json_score > json {
            json = json_score;
        }
    }
    let quality = |score: Option<(u8, f32)>| score.map_or(0.0, |(_, quality)| quality);
    let v1_quality = quality(webhook);
    if plain_json && quality(json) > v1_quality {
        Some(JSON_MEDIA_TYPE)
    } else if v1_quality > 0.0 {
        Some(WEBHOOK_MEDIA_TYPE)
    } else {
        None
    }
}

fn match_parameters(range: &mime::Mime) -> Option<(f32, bool)> {
    let mut versioned = false;
    for (name, value) in range.params() {
        if name == "q" {
            let quality = value.as_str().parse().ok()?;
            return (0.0..=1.0)
                .contains(&quality)
                .then_some((quality, versioned));
        }
        if range.essence_str() != WEBHOOK_ESSENCE || name != "version" || value != "1" || versioned
        {
            return None;
        }
        versioned = true;
    }
    Some((1.0, versioned))
}

fn accept_ranges(value: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let mut escaped = false;
    value.split(move |ch| {
        if escaped {
            escaped = false;
        } else if quoted && ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            quoted = !quoted;
        } else if ch == ',' && !quoted {
            return true;
        }
        false
    })
}
