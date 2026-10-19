//! A thin Service adapter. Readiness does not reserve execution capacity.
use crate::{EmbeddedGateway, GatewayBody};
use bytes::Bytes;
use futures_util::future::BoxFuture;
use http::{Request, Response};
use http_body::Body;
use std::{
    convert::Infallible,
    task::{Context, Poll},
};
use tower_service::Service;
#[derive(Clone)]
pub struct GatewayService {
    gateway: EmbeddedGateway,
}
impl GatewayService {
    pub fn new(gateway: EmbeddedGateway) -> Self {
        Self { gateway }
    }
}
impl<B> Service<Request<B>> for GatewayService
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Send,
{
    type Response = Response<GatewayBody>;
    type Error = Infallible;
    type Future = BoxFuture<'static, Result<Self::Response, Infallible>>;
    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }
    fn call(&mut self, request: Request<B>) -> Self::Future {
        let gateway = self.gateway.clone();
        Box::pin(async move { Ok(gateway.handle(request).await) })
    }
}
