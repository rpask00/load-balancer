//! HTTP front of a balancer node: the admin API and the reverse proxy.

use crate::load_balancer::load_balancer::LoadBalancer;
use crate::load_balancer::state::Command;
use crate::load_balancer::strategy::LoadBalancingPolicy;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use std::str::FromStr;
use std::sync::{Arc, RwLock};

pub type SharedLoadBalancer = Arc<RwLock<LoadBalancer>>;

/// `POST /strategy` is the admin endpoint; every other request (including
/// other methods on `/strategy`) is proxied to a worker.
pub fn router(load_balancer: SharedLoadBalancer) -> Router {
    Router::new()
        .route("/strategy", post(set_strategy).fallback(proxy))
        .fallback(proxy)
        .with_state(load_balancer)
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, message.into()).into_response()
}

async fn proxy(State(load_balancer): State<SharedLoadBalancer>, req: Request) -> Response {
    let selected = match load_balancer.read() {
        Ok(lb) => lb.strategy.select_worker(&lb.workers),
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let worker = match selected {
        Ok(worker) => worker,
        Err(e) => return error(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    };

    // `worker` (an Arc clone) stays alive until the response headers arrive;
    // that's what the connection-based strategies count.
    match worker.forward(req).await {
        Ok(response) => response.map(Body::new),
        Err(e) => {
            log::warn!("{} ({}) failed: {e}", worker.name, worker.addr);
            error(StatusCode::BAD_GATEWAY, format!("worker {} failed", worker.name))
        }
    }
}

/// Body: `{"strategy": "Round Robin" | "Least Connections" | "Least Load" | "Auto"}`.
/// The Content-Type header isn't required.
async fn set_strategy(State(load_balancer): State<SharedLoadBalancer>, body: Bytes) -> Response {
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();

    let Some(name) = body["strategy"].as_str() else {
        return error(StatusCode::BAD_REQUEST, r#"expected a JSON body {"strategy": "..."}"#);
    };

    let command = if name.eq_ignore_ascii_case("auto") {
        Command::EnableAutoStrategy
    } else {
        match LoadBalancingPolicy::from_str(name) {
            Ok(policy) => Command::SetStrategy(policy),
            Err(_) => return error(StatusCode::BAD_REQUEST, format!("unknown strategy: {name}")),
        }
    };

    let result = match load_balancer.write() {
        Ok(mut lb) => lb.execute(command),
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    match result {
        Ok(_) => (StatusCode::OK, "ok").into_response(),
        Err(e) => error(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
    }
}
