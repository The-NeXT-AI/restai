//! Fixed-service Responses WebSocket over a single HTTP/2 stream.
use super::super::{Import, ResponsesStream, policy};
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

// A private CONNECT service ID, never a destination to dial. One H2 stream
// carries one RFC 6455 session, including close frames and backpressure.
const RESPONSES_SERVICE: &str = "responses-ws-v1.restai.invalid:443";
const MODEL: &str = "x-restai-ws-model";

impl Import {
    pub(in crate::gateway::engine) async fn open_responses_stream(
        &self,
        model: &str,
    ) -> Result<(TokioIo<hyper::upgrade::Upgraded>, OwnedSemaphorePermit)> {
        let pool = self.reverse.as_ref().ok_or_else(offline)?;
        let StreamSlot {
            mut sender,
            permit,
            channel,
        } = pool.select_stream(None, true)?;
        let request = Request::builder()
            .method(Method::CONNECT)
            .uri(RESPONSES_SERVICE)
            .header(header::AUTHORIZATION, self.token.clone())
            .header(MODEL, URL_SAFE_NO_PAD.encode(model))
            .body(reqwest::Body::default())
            .map_err(Error::http)?;
        sender.ready().await.map_err(|_| offline())?;
        if channel.ready().is_none() || pool.epoch() != Some(channel.epoch) {
            return Err(offline());
        }
        let response = sender.send_request(request).await.map_err(|_| offline())?;
        if response.status() != StatusCode::OK {
            return Err(policy(
                match response.status() {
                    StatusCode::NOT_FOUND | StatusCode::FORBIDDEN => StatusCode::NOT_FOUND,
                    StatusCode::TOO_MANY_REQUESTS => StatusCode::TOO_MANY_REQUESTS,
                    _ => StatusCode::SERVICE_UNAVAILABLE,
                },
                "federation_responses_session_rejected",
            ));
        }
        let io = hyper::upgrade::on(response).await.map_err(|_| offline())?;
        Ok((TokioIo::new(io), permit))
    }
}

impl PreparedGateway {
    pub(super) fn authorize_responses_stream<B>(&self, req: &mut Request<B>) -> Result<()> {
        let denied = || policy(StatusCode::NOT_FOUND, "federation_responses_not_shared");
        if req.uri().authority().map(|a| a.as_str()) != Some(RESPONSES_SERVICE)
            || req.uri().path_and_query().is_some()
            || req.extensions().get::<hyper::ext::Protocol>().is_some()
        {
            return Err(denied());
        }
        let federation = self.federation.as_ref().ok_or_else(denied)?;
        let caller = federation.authenticate(req.headers())?;
        let export = &federation.exports[caller.0];
        let grant = export
            .ws_grant(&self.registry.import_policy)
            .ok_or_else(denied)?;
        let stop = self
            .resources
            .federation
            .active
            .lock()
            .expect("active federation bank poisoned")
            .grants
            .get(&grant)
            .cloned()
            .ok_or_else(denied)?;
        if single(req.headers(), MODEL) != Some(URL_SAFE_NO_PAD.encode(&grant.model).as_str()) {
            return Err(denied());
        }
        // No caller-supplied URL, headers, API key or routing override survives.
        req.headers_mut().clear();
        if let Some(service) = &export.service {
            req.headers_mut()
                .insert(header::AUTHORIZATION, service.clone());
        }
        *req.method_mut() = Method::GET;
        *req.uri_mut() = http::Uri::from_static(wire::RESPONSES);
        req.extensions_mut().insert(ResponsesStream(stop));
        Ok(())
    }
}
