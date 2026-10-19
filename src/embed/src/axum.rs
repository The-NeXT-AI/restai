//! Optional Axum adapter; the core library never depends on this module.
use crate::EmbeddedGateway;
use ::axum::{
    Router,
    body::Body,
    extract::{Request, State},
    response::Response,
};
/// Mount with Router::nest: only the matched host prefix is stripped. No health
/// or management routes are installed. Host middleware must not collect SSE.
pub fn router(gateway: EmbeddedGateway) -> Router {
    Router::new().fallback(dispatch).with_state(gateway)
}
async fn dispatch(State(gateway): State<EmbeddedGateway>, request: Request) -> Response {
    gateway
        .handle(request)
        .await
        .map(|body| Body::new(body.into_bytes_body()))
}
