use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use hyper::Response;

pub mod load_balancer;
pub mod state;
pub mod strategy;
pub mod worker;
pub mod decision_engine;

pub type BodyError = Box<dyn std::error::Error + Send + Sync>;
pub type BoxBodyResponse = Response<BoxBody<Bytes, BodyError>>;
