#![allow(clippy::enum_variant_names)]

use std::{
    collections::{HashMap, hash_map::Entry},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    task::{self, Poll},
    time::Duration,
};

use anyhow::{Context, Error, anyhow};
use axum::{
    BoxError, Router,
    body::{Body, HttpBody},
    extract::{Request, State},
    handler::Handler,
    middleware::from_fn_with_state,
    response::{IntoResponse, Response},
};
use axum_extra::middleware::option_layer;
use bytes::{Buf, Bytes};
use derive_new::new;
use http::{HeaderValue, StatusCode, request::Parts};
use http_body::{Frame, SizeHint};
use http_body_util::{BodyExt, Full};
use ic_bn_lib::{
    http::{
        extract_authority, extract_host,
        headers::X_FORWARDED_HOST,
        middleware::{RemoteAddr, request_meta, waf::WafLayer},
    },
    lb::backend_router::Error as BackendRouterError,
    vector::client::Vector,
};
use prometheus::Registry;
use strum::IntoStaticStr;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task::AbortHandle,
    time::{sleep, timeout},
};
use tower::{ServiceBuilder, ServiceExt};
use tracing::info;

use crate::{
    backend::{BackendManager, REQUEST_CONTEXT},
    cli::Cli,
    middleware::{
        self,
        metrics::{Metrics, MetricsState},
    },
};

#[derive(Clone, Debug, thiserror::Error, IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum ErrorCause {
    #[error("Backend request error: {0}")]
    BackendRequestError(String),
    #[error("Backend body error: {0}")]
    BackendBodyError(String),
    #[error("Backend timeout")]
    BackendTimeout,
    #[error("No authority")]
    NoAuthority,
    #[error("Service not ready")]
    ServiceNotReady,
    #[error("No healthy backends available")]
    NoHealthyBackends,
    #[error("Timed out buffering the request body")]
    RequestBodyBufferTimeout,
}

impl IntoResponse for ErrorCause {
    fn into_response(self) -> Response {
        let status = match self {
            Self::BackendRequestError(_) | Self::BackendBodyError(_) => StatusCode::BAD_GATEWAY,
            Self::BackendTimeout => StatusCode::GATEWAY_TIMEOUT,
            Self::NoAuthority => StatusCode::BAD_REQUEST,
            Self::ServiceNotReady | Self::NoHealthyBackends => StatusCode::SERVICE_UNAVAILABLE,
            Self::RequestBodyBufferTimeout => StatusCode::REQUEST_TIMEOUT,
        };

        // Do not expose the internal error details to the client, they're only for logs & metrics
        let body = match self {
            Self::BackendRequestError(_) => "Backend request error".into(),
            Self::BackendBodyError(_) => "Backend body error".into(),
            _ => self.to_string(),
        };

        let mut response = (status, body).into_response();
        response.extensions_mut().insert(self);
        response
    }
}

#[derive(Clone, Debug)]
pub struct Retries(pub u8);

#[allow(clippy::too_many_arguments)]
#[derive(Debug, new)]
pub struct HandlerState {
    backend_manager: Arc<BackendManager>,
    request_body_buffer: bool,
    request_body_size_limit: usize,
    request_body_timeout: Duration,
    response_body_buffer: bool,
    response_body_size_limit: usize,
    response_body_timeout: Duration,
    response_body_send_timeout: Duration,
    /// Memory left for buffering bodies
    body_buffer_budget: Arc<BodyBudget>,
    retry_attempts: u8,
    retry_interval: Duration,
    retry_interval_no_healthy_nodes: Duration,
}

/// Memory budget for buffering bodies, shared by all clients with a limit for each client
#[derive(Debug)]
struct BodyBudget {
    /// Bytes that are left in total
    total: Arc<Semaphore>,
    /// Maximum number of bytes that the bodies of a single client can hold
    per_client: usize,
    /// Bytes held by the bodies of each client
    clients: Mutex<HashMap<IpAddr, usize>>,
}

impl BodyBudget {
    fn new(total: usize, per_client: usize) -> Self {
        Self {
            total: Arc::new(Semaphore::new(total.min(Semaphore::MAX_PERMITS))),
            per_client,
            clients: Mutex::new(HashMap::new()),
        }
    }

    /// Creates an empty share of the budget for the given client
    fn permit(self: &Arc<Self>, client: IpAddr) -> BudgetPermit {
        BudgetPermit {
            budget: self.clone(),
            client,
            permit: None,
        }
    }
}

/// Share of the body buffering budget held by a client, it is returned when dropped
struct BudgetPermit {
    budget: Arc<BodyBudget>,
    client: IpAddr,
    permit: Option<OwnedSemaphorePermit>,
}

impl BudgetPermit {
    /// Number of bytes held
    fn size(&self) -> usize {
        self.permit
            .as_ref()
            .map_or(0, OwnedSemaphorePermit::num_permits)
    }

    /// Takes `n` more bytes of the budget, if both the client's share and the total allow it
    fn grow(&mut self, n: usize) -> bool {
        let mut clients = self
            .budget
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let held = clients.get(&self.client).copied().unwrap_or(0);
        if held + n > self.budget.per_client {
            return false;
        }

        let Some(permit) = u32::try_from(n)
            .ok()
            .and_then(|n| self.budget.total.clone().try_acquire_many_owned(n).ok())
        else {
            return false;
        };

        match &mut self.permit {
            Some(v) => v.merge(permit),
            None => self.permit = Some(permit),
        }
        clients.insert(self.client, held + n);

        true
    }

    /// Whether there's any budget left to grow into
    fn can_grow(&self) -> bool {
        let clients = self
            .budget
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        clients.get(&self.client).copied().unwrap_or(0) < self.budget.per_client
            && self.budget.total.available_permits() > 0
    }
}

impl Drop for BudgetPermit {
    fn drop(&mut self) {
        if self.permit.is_none() {
            return;
        }

        let n = self.size();
        let mut clients = self
            .budget
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        if let Entry::Occupied(mut e) = clients.entry(self.client) {
            *e.get_mut() -= n;
            if *e.get() == 0 {
                e.remove();
            }
        }
    }
}

/// Identifies the client that a body's share of the buffering budget is counted against:
/// its IP address, or its /64 subnet for IPv6, as a single client usually has all of it
fn client_addr(request: &Request) -> IpAddr {
    match request
        .extensions()
        .get::<RemoteAddr>()
        .map(|x| x.0.to_canonical())
    {
        Some(IpAddr::V6(v)) => IpAddr::V6(Ipv6Addr::from_bits(v.to_bits() & (u128::MAX << 64))),
        Some(v) => v,
        None => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    }
}

/// Buffered body data that holds its share of the buffering budget until it is freed
struct BudgetedBuffer {
    data: Vec<u8>,
    _permit: BudgetPermit,
}

impl AsRef<[u8]> for BudgetedBuffer {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// Body whose start was read into memory before the buffering budget ran out.
/// The part that was read is sent like a buffered body, then the rest is streamed.
struct PartialBody {
    head: Option<BufferedBody>,
    chunk: Option<Bytes>,
    rest: Body,
}

impl http_body::Body for PartialBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();

        if let Some(head) = &mut this.head {
            match Pin::new(head).poll_frame(cx) {
                Poll::Ready(None) => this.head = None,
                Poll::Ready(Some(Err(e))) => {
                    // The send timeout expired, so the body ends here
                    this.head = None;
                    this.chunk = None;
                    this.rest = Body::empty();
                    return Poll::Ready(Some(Err(axum::Error::new(e))));
                }
                v => return v.map_err(axum::Error::new),
            }
        }

        if let Some(v) = this.chunk.take() {
            return Poll::Ready(Some(Ok(Frame::data(v))));
        }

        Pin::new(&mut this.rest).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.head.is_none() && self.chunk.is_none() && self.rest.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        let head = self
            .head
            .as_ref()
            .map_or_else(|| SizeHint::with_exact(0), http_body::Body::size_hint);
        let chunk = self.chunk.as_ref().map_or(0, |x| x.len() as u64);
        let rest = self.rest.size_hint();

        let mut hint = SizeHint::new();
        hint.set_lower(head.lower() + chunk + rest.lower());
        if let Some((a, b)) = head.upper().zip(rest.upper()) {
            hint.set_upper(a + chunk + b);
        }
        hint
    }
}

/// Reads the body of at most `size` bytes into a single buffer, failing if it's bigger.
/// The buffer and its share of the budget in `permit` grow as the data arrives,
/// so a body holds no more than twice the memory of what it has actually sent.
/// The data is copied out of each frame as it arrives, so the memory used does not depend on
/// how the body is split into frames. The returned `Bytes` and all its clones keep the budget
/// until the buffer is freed.
/// If the budget runs out, the body is returned with the data read so far put back in front,
/// which is freed with its budget if it's not sent within `send_timeout`.
/// If there's no budget left at all, the body is returned without waiting for any of it.
async fn read_body(
    mut body: Body,
    size: usize,
    mut permit: BudgetPermit,
    send_timeout: Duration,
) -> Result<Result<Bytes, Body>, BoxError> {
    if size > 0 && !permit.can_grow() {
        return Ok(Err(body));
    }

    let mut data = Vec::new();

    while let Some(frame) = body.frame().await {
        let Ok(chunk) = frame?.into_data() else {
            continue;
        };

        let len = data.len() + chunk.len();
        if len > size {
            return Err("length limit exceeded".into());
        }

        // Grow the buffer by doubling it up to `size`, taking the budget for it beforehand
        if len > permit.size() {
            let new_size = len.max(permit.size() * 2).min(size);
            if !permit.grow(new_size - permit.size()) {
                let head = (!data.is_empty()).then(|| {
                    let data = Bytes::from_owner(BudgetedBuffer {
                        data,
                        _permit: permit,
                    });
                    BufferedBody::new(data, send_timeout)
                });

                return Ok(Err(Body::new(PartialBody {
                    head,
                    chunk: Some(chunk),
                    rest: body,
                })));
            }
            data.reserve_exact(new_size - data.len());
        }

        data.extend_from_slice(&chunk);
    }

    Ok(Ok(Bytes::from_owner(BudgetedBuffer {
        data,
        _permit: permit,
    })))
}

/// Size of the chunks in which a buffered body is passed to the HTTP server or client
const BUFFERED_BODY_CHUNK_SIZE: usize = 64 * 1024;

/// Body buffered in memory: a response body, or the part of a body read before the budget ran out.
///
/// The data is handed out in small copied chunks so that the HTTP server or client does not keep
/// the buffer alive after it is released, and only takes what the peer is ready to receive.
/// The buffer and its share of the buffering budget are released once everything is handed out,
/// or when the send timeout expires, even if the peer stopped reading.
/// In the latter case the body fails the next time it is polled.
struct BufferedBody {
    data: Arc<Mutex<Option<Bytes>>>,
    done: bool,
    reaper: AbortHandle,
}

impl BufferedBody {
    fn new(data: Bytes, send_timeout: Duration) -> Self {
        let data = Arc::new(Mutex::new(Some(data)));

        let data_weak = Arc::downgrade(&data);
        let reaper = tokio::spawn(async move {
            sleep(send_timeout).await;
            if let Some(v) = data_weak.upgrade() {
                v.lock().unwrap_or_else(PoisonError::into_inner).take();
            }
        })
        .abort_handle();

        Self {
            data,
            done: false,
            reaper,
        }
    }
}

impl Drop for BufferedBody {
    fn drop(&mut self) {
        self.reaper.abort();
    }
}

impl http_body::Body for BufferedBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut task::Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }

        let mut data = this.data.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(buf) = data.as_mut() else {
            this.done = true;
            return Poll::Ready(Some(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out sending the buffered body",
            ))));
        };

        let n = buf.len().min(BUFFERED_BODY_CHUNK_SIZE);
        let chunk = Bytes::copy_from_slice(&buf[..n]);
        buf.advance(n);

        // Release the buffer and the budget as soon as everything is handed out
        if buf.is_empty() {
            *data = None;
            this.done = true;
        }
        drop(data);

        Poll::Ready((!chunk.is_empty()).then(|| Ok(Frame::data(chunk))))
    }

    fn is_end_stream(&self) -> bool {
        self.done
    }

    fn size_hint(&self) -> SizeHint {
        if self.done {
            return SizeHint::with_exact(0);
        }

        self.data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map_or_else(SizeHint::default, |buf| {
                SizeHint::with_exact(buf.len() as u64)
            })
    }
}

/// Buffers the request body of at most `size` bytes.
/// If the budget runs out, returns the request with the body read so far put back.
async fn buffer_request(
    state: &HandlerState,
    request: Request,
    size: usize,
    permit: BudgetPermit,
) -> Result<Result<(Parts, Full<Bytes>), Request>, Error> {
    // Buffer the request body
    let (parts, body) = request.into_parts();
    let read = read_body(body, size, permit, state.request_body_timeout);
    let body = match timeout(state.request_body_timeout, read).await {
        Ok(Ok(Ok(v))) => v,
        Ok(Ok(Err(body))) => return Ok(Err(Request::from_parts(parts, body))),
        Ok(Err(e)) => {
            let e = anyhow!(e);
            info!("Unable to buffer the request body: {e:#}");
            return Err(e);
        }
        Err(_) => {
            info!("Timed out buffering the request body");
            return Err(anyhow!("timed out buffering the request body"));
        }
    };
    let body = Full::new(body);

    Ok(Ok((parts, body)))
}

/// Buffers the response body, counting it against the given client's share of the budget
async fn buffer_response(state: &HandlerState, response: Response, client: IpAddr) -> Response {
    // Return the response as-is if no buffering was requested
    if !state.response_body_buffer {
        return response;
    }

    // Check if the response body size is known and it is small enough
    let Some(size) = response
        .body()
        .size_hint()
        .exact()
        .filter(|x| *x <= state.response_body_size_limit as u64)
        .and_then(|x| usize::try_from(x).ok())
    else {
        // Return the response as-is if the body isn't bufferable
        return response;
    };

    // Buffer the response
    let (parts, body) = response.into_parts();
    let backend = REQUEST_CONTEXT
        .try_with(|x| x.clone())
        .unwrap_or_default()
        .into_inner()
        .backend
        .map_or_else(|| "unknown".into(), |x| x.name.clone());

    let read = read_body(
        body,
        size,
        state.body_buffer_budget.permit(client),
        state.response_body_send_timeout,
    );
    let Ok(body) = timeout(state.response_body_timeout, read).await else {
        info!("Timed out reading response body from backend '{backend}'");
        return ErrorCause::BackendTimeout.into_response();
    };

    let body = match body {
        // The budget ran out, so the rest of the body is streamed
        Ok(Err(body)) => return Response::from_parts(parts, body),
        // An empty body must report its end upfront, otherwise HTTP/2 would add `Content-Length`
        Ok(Ok(v)) if v.is_empty() => Body::empty(),
        Ok(Ok(v)) => Body::new(BufferedBody::new(v, state.response_body_send_timeout)),
        Err(e) => {
            info!("Unable to read response body from backend '{backend}': {e:#}");
            return ErrorCause::BackendBodyError(format!("{e:#}")).into_response();
        }
    };

    // Store the flag for the metrics
    let _ = REQUEST_CONTEXT.try_with(|x| {
        x.borrow_mut().response_body_buffered = true;
    });

    Response::from_parts(parts, body)
}

pub async fn handler(State(state): State<Arc<HandlerState>>, mut request: Request) -> Response {
    let Some(host) = extract_authority(&request).map(|x| x.to_string()) else {
        return ErrorCause::NoAuthority.into_response();
    };

    let Some(backend_router) = state.backend_manager.get_backend_router() else {
        return ErrorCause::ServiceNotReady.into_response();
    };

    request.headers_mut().insert(
        X_FORWARDED_HOST,
        HeaderValue::from_maybe_shared(Bytes::from(host)).unwrap(), // Host is guaranteed to fit into HeaderValue
    );

    let client = client_addr(&request);

    // Buffer the request body only if:
    // - Its size is known and it is small enough, and:
    //   * We want to do retries
    //     or
    //   * We were told to buffer it explicitly
    // - It fits into the buffering budget, which is held until the buffered body is freed
    let size = request
        .body()
        .size_hint()
        .exact()
        .filter(|x| *x <= state.request_body_size_limit as u64)
        .filter(|_| state.retry_attempts > 1 || state.request_body_buffer)
        .and_then(|x| usize::try_from(x).ok());

    let request = match size {
        Some(size) => {
            let permit = state.body_buffer_budget.permit(client);
            match buffer_request(&state, request, size, permit).await {
                Ok(v) => v,
                Err(_) => return ErrorCause::RequestBodyBufferTimeout.into_response(),
            }
        }
        None => Err(request),
    };

    let (parts, body) = match request {
        Ok(v) => v,
        Err(request) => {
            let response = match backend_router.execute(request).await {
                Err(BackendRouterError::NoHealthyNodes) => {
                    info!("Unable to execute the request: No healthy backends available");
                    return ErrorCause::NoHealthyBackends.into_response();
                }
                Err(BackendRouterError::Inner(e)) => {
                    info!("Unable to execute the request: {e:#}");
                    return ErrorCause::BackendRequestError(format!("{e:#}")).into_response();
                }
                Ok(v) => v,
            };

            return buffer_response(&state, response, client).await;
        }
    };

    // Store the flag for the metrics
    let _ = REQUEST_CONTEXT.try_with(|x| {
        x.borrow_mut().request_body_buffered = true;
    });

    let mut retries = state.retry_attempts;
    let mut delay = state.retry_interval;

    let mut response = loop {
        let body = Body::new(body.clone());
        let request = Request::from_parts(parts.clone(), body);

        let error_response = match backend_router.execute(request).await {
            Err(BackendRouterError::NoHealthyNodes) => {
                info!("Unable to execute the request: No healthy backends available");
                sleep(state.retry_interval_no_healthy_nodes).await;
                ErrorCause::NoHealthyBackends.into_response()
            }
            Err(BackendRouterError::Inner(e)) => {
                info!("Unable to execute the request: {e:#}");
                sleep(delay).await;
                delay *= 2;
                ErrorCause::BackendRequestError(format!("{e:#}")).into_response()
            }
            Ok(v) => {
                break v;
            }
        };

        retries -= 1;
        if retries == 0 {
            return error_response;
        }
    };

    // No more retries, so release our copy of the request body and its share of the budget
    drop(body);

    response
        .extensions_mut()
        .insert(Retries(state.retry_attempts - retries));

    buffer_response(&state, response, client).await
}

/// Creates top-level Axum Router
pub fn setup_axum_router(
    cli: &Cli,
    router_api: Option<Router>,
    backend_manager: Arc<BackendManager>,
    vector: Option<Arc<Vector>>,
    registry: &Registry,
    waf_layer: Option<WafLayer>,
) -> anyhow::Result<Router> {
    let state = Arc::new(HandlerState::new(
        backend_manager,
        cli.network.network_request_body_buffer,
        cli.limits.limits_request_body_size,
        cli.limits.limits_request_body_timeout,
        cli.network.network_response_body_buffer,
        cli.limits.limits_response_body_size,
        cli.limits.limits_response_body_timeout,
        cli.limits.limits_response_body_send_timeout,
        Arc::new(BodyBudget::new(
            cli.limits.limits_buffered_body_size_total,
            cli.limits.limits_buffered_body_size_per_client,
        )),
        cli.retry.retry_attempts,
        cli.retry.retry_interval,
        cli.health.health_check_interval.div_f64(4.0),
    ));

    let api_hostname = cli.api.api_hostname.clone().map(|x| x.to_string());
    let metrics = Metrics::new(registry);
    let metrics_state = Arc::new(MetricsState::new(
        vector,
        metrics,
        cli.log.log_requests,
        cli.log.log_requests_long,
    ));

    let middlewares = ServiceBuilder::new()
        .layer(from_fn_with_state(
            Arc::new(
                request_meta::RequestMetaState::new_with_geoip_db(
                    cli.network.network_trust_x_real_ip_from.clone(),
                    cli.network.network_trust_x_request_id_from.clone(),
                    cli.misc.geoip_db.clone(),
                )
                .context("unable to build RequestMeta state")?,
            ),
            request_meta::middleware,
        ))
        .layer(from_fn_with_state(
            metrics_state,
            middleware::metrics::middleware,
        ))
        .layer(option_layer(waf_layer));

    Ok(Router::new()
        .fallback(|request: Request| async move {
            let Some(host) = extract_authority(&request) else {
                return Ok(ErrorCause::NoAuthority.into_response());
            };

            // See if we have API enabled
            if let Some(v) = router_api {
                // Check if the request's host matches API hostname
                if api_hostname
                    .zip(extract_host(host))
                    .is_some_and(|(a, b)| a == b)
                {
                    return v.oneshot(request).await;
                }
            }

            Ok(handler.call(request, state).await)
        })
        .layer(middlewares))
}

#[cfg(test)]
mod test {
    use std::{
        collections::VecDeque,
        convert::Infallible,
        net::SocketAddr,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use clap::Parser;
    use http::header::HOST;
    use http_body_util::Limited;
    use ic_bn_lib::http::HyperClient;
    use serde_json::json;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };
    use tokio_util::{io::ReaderStream, sync::CancellationToken};
    use url::Url;

    use crate::backend::{BackendConf, Config, RequestContext};

    use super::*;

    fn new_backend_manager() -> Arc<BackendManager> {
        Arc::new(BackendManager::new(
            Arc::new(HyperClient::default()),
            PathBuf::new(),
            Duration::from_secs(1),
            Duration::from_secs(1),
            &Registry::new(),
        ))
    }

    fn backend_conf(name: &str, url: &str) -> BackendConf {
        BackendConf {
            name: name.into(),
            url: Url::parse(url).unwrap(),
            enabled: true,
            weight: 1,
        }
    }

    // `Config`'s fields are private to the `backend` module, so it can only be built here
    // through its `Deserialize` impl rather than a struct literal.
    fn new_config(backends: &[BackendConf], fallback: Option<&[BackendConf]>) -> Config {
        serde_json::from_value(json!({
            "strategy": "least_outstanding_requests",
            "backends": backends,
            "fallback": fallback,
        }))
        .unwrap()
    }

    #[derive(Clone, Copy)]
    enum FakeBackendBehavior {
        /// Drops the connection without responding, simulating a backend that refuses requests.
        Drop,
        /// Sends response headers promising more data than it ever sends, then never closes.
        StallBody,
        /// Sends response headers promising more data than it ever sends, then closes.
        TruncateBody,
        /// Sends a complete response with a 5-byte body.
        Respond,
    }

    /// Spawns a minimal HTTP/1.1 server that answers `/health` with 200 OK and reacts to any
    /// other request according to `behavior`, to exercise backend failure modes deterministically.
    async fn spawn_fake_backend(behavior: FakeBackendBehavior) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    loop {
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            let mut chunk = [0u8; 512];
                            match socket.read(&mut chunk).await {
                                Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                                _ => return,
                            }
                        }

                        let is_health = buf.starts_with(b"GET /health");
                        buf.clear();

                        if is_health {
                            if socket
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                                .await
                                .is_err()
                            {
                                return;
                            }
                            continue;
                        }

                        match behavior {
                            FakeBackendBehavior::Drop => return,
                            FakeBackendBehavior::StallBody => {
                                let _ = socket
                                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhi")
                                    .await;
                                std::future::pending::<()>().await;
                            }
                            FakeBackendBehavior::Respond => {
                                if socket
                                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello")
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            FakeBackendBehavior::TruncateBody => {
                                let _ = socket
                                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhi")
                                    .await;
                                return;
                            }
                        }
                    }
                });
            }
        });

        addr
    }

    const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    fn new_state(response_body_buffer: bool, response_body_size_limit: usize) -> HandlerState {
        HandlerState::new(
            new_backend_manager(),
            false,
            1024,
            Duration::from_secs(1),
            response_body_buffer,
            response_body_size_limit,
            Duration::from_secs(1),
            Duration::from_secs(10),
            Arc::new(BodyBudget::new(1 << 30, 1 << 30)),
            1,
            Duration::from_millis(1),
            Duration::from_millis(1),
        )
    }

    #[tokio::test]
    async fn test_error_cause_into_response() {
        let cases: Vec<(ErrorCause, StatusCode, &str)> = vec![
            (
                ErrorCause::BackendRequestError("connection refused".into()),
                StatusCode::BAD_GATEWAY,
                "Backend request error",
            ),
            (
                ErrorCause::BackendBodyError("unexpected eof".into()),
                StatusCode::BAD_GATEWAY,
                "Backend body error",
            ),
            (
                ErrorCause::BackendTimeout,
                StatusCode::GATEWAY_TIMEOUT,
                "Backend timeout",
            ),
            (
                ErrorCause::NoAuthority,
                StatusCode::BAD_REQUEST,
                "No authority",
            ),
            (
                ErrorCause::ServiceNotReady,
                StatusCode::SERVICE_UNAVAILABLE,
                "Service not ready",
            ),
            (
                ErrorCause::NoHealthyBackends,
                StatusCode::SERVICE_UNAVAILABLE,
                "No healthy backends available",
            ),
            (
                ErrorCause::RequestBodyBufferTimeout,
                StatusCode::REQUEST_TIMEOUT,
                "Timed out buffering the request body",
            ),
        ];

        for (err, expected_status, expected_body) in cases {
            let expected_name: &'static str = (&err).into();
            let expected_text = err.to_string();

            let response = err.into_response();
            assert_eq!(response.status(), expected_status);

            let (actual_name, actual_text) = {
                let ext = response
                    .extensions()
                    .get::<ErrorCause>()
                    .expect("ErrorCause extension should be set");
                let name: &'static str = ext.into();
                (name, ext.to_string())
            };
            assert_eq!(actual_name, expected_name);
            assert_eq!(actual_text, expected_text);

            // The detailed error must stay in the extension only, never in the client-visible body
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body, Bytes::from(expected_body));
        }
    }

    #[tokio::test]
    async fn test_buffer_response_disabled_passes_through() {
        let state = new_state(false, 1024);
        let response = Response::new(Body::from(Bytes::from_static(b"hello")));

        let response = buffer_response(&state, response, CLIENT).await;
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"hello");
    }

    #[tokio::test]
    async fn test_buffer_response_buffers_small_body() {
        let state = new_state(true, 1024);
        let response = Response::new(Body::from(Bytes::from_static(b"hello")));

        let response = buffer_response(&state, response, CLIENT).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"hello");
    }

    #[tokio::test]
    async fn test_buffer_response_skips_body_over_limit() {
        // Body size hint (5 bytes) exceeds the configured limit (2), so it's left untouched
        let state = new_state(true, 2);
        let response = Response::new(Body::from(Bytes::from_static(b"hello")));

        let response = buffer_response(&state, response, CLIENT).await;
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"hello");
    }

    #[tokio::test]
    async fn test_buffer_request_ok() {
        let state = new_state(false, 1024);
        let budget = Arc::new(BodyBudget::new(1024, 1024));
        let request = Request::new(Body::from(Bytes::from_static(b"payload")));

        let Ok(Ok((_, body))) = buffer_request(&state, request, 7, budget.permit(CLIENT)).await
        else {
            panic!("the request body should be buffered");
        };

        // Clones of the buffered body, e.g. held by the HTTP client, keep the budget
        let clone = body.clone();
        drop(body);
        assert_eq!(budget.total.available_permits(), 1017);

        let bytes = clone.collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], b"payload");
        drop(bytes);
        assert_eq!(budget.total.available_permits(), 1024);
    }

    #[tokio::test]
    async fn test_buffer_request_too_big() {
        let state = new_state(false, 1024);
        let budget = Arc::new(BodyBudget::new(1024, 1024));
        let request = Request::new(Body::from(Bytes::from_static(b"payload")));

        let result = buffer_request(&state, request, 3, budget.permit(CLIENT)).await;
        assert!(result.is_err());
    }

    /// Body made of the given frames
    struct FramesBody(VecDeque<Bytes>);

    impl http_body::Body for FramesBody {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            self: Pin<&mut Self>,
            _cx: &mut task::Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            Poll::Ready(self.get_mut().0.pop_front().map(|x| Ok(Frame::data(x))))
        }
    }

    /// Allocation that counts how many of its kind are alive
    struct TrackedAlloc(Vec<u8>, Arc<AtomicUsize>);

    impl AsRef<[u8]> for TrackedAlloc {
        fn as_ref(&self) -> &[u8] {
            &self.0
        }
    }

    impl Drop for TrackedAlloc {
        fn drop(&mut self) {
            self.1.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn test_read_body_does_not_keep_frames() {
        // Each frame is a tiny slice of a much bigger allocation, like the buffers Hyper reads into
        let alive = Arc::new(AtomicUsize::new(0));
        let frames = (0..1000u32)
            .map(|i| {
                alive.fetch_add(1, Ordering::SeqCst);
                let v = u8::try_from(i % 256).unwrap();
                Bytes::from_owner(TrackedAlloc(vec![v; 8192], alive.clone())).slice(0..1)
            })
            .collect();

        let budget = Arc::new(BodyBudget::new(1000, 1000));
        let read = read_body(
            Body::new(FramesBody(frames)),
            1000,
            budget.permit(CLIENT),
            Duration::from_secs(10),
        );
        let Ok(Ok(body)) = read.await else {
            panic!("the body should be buffered");
        };

        // The data is copied out and none of the frames' allocations are kept
        assert_eq!(alive.load(Ordering::SeqCst), 0);
        assert_eq!(body.len(), 1000);
        assert!(
            body.iter()
                .enumerate()
                .all(|(i, x)| usize::from(*x) == i % 256)
        );

        // The buffer keeps its share of the budget until it's freed, including clones
        let clone = body.clone();
        drop(body);
        assert_eq!(budget.total.available_permits(), 0);
        drop(clone);
        assert_eq!(budget.total.available_permits(), 1000);
    }

    /// Body of 15 bytes in 3 frames that doesn't fit into a budget of 8 bytes
    async fn read_body_over_budget(budget: &Arc<BodyBudget>, send_timeout: Duration) -> Body {
        let frames = [&b"hello"[..], b"world", b"again"]
            .map(Bytes::from_static)
            .into();

        let read = read_body(
            Body::new(FramesBody(frames)),
            15,
            budget.permit(CLIENT),
            send_timeout,
        );
        let Ok(Err(body)) = read.await else {
            panic!("the body should not fit into the budget");
        };
        body
    }

    #[tokio::test]
    async fn test_read_body_over_budget_streams_the_rest() {
        let budget = Arc::new(BodyBudget::new(8, 8));
        let body = read_body_over_budget(&budget, Duration::from_secs(10)).await;

        // The part that was read keeps its share of the budget until it's sent
        assert_eq!(budget.total.available_permits(), 3);
        assert_eq!(body.size_hint().lower(), 10);

        let data = body.collect().await.unwrap().to_bytes();
        assert_eq!(&data[..], b"helloworldagain");
        drop(data);
        assert_eq!(budget.total.available_permits(), 8);
    }

    #[tokio::test]
    async fn test_read_body_over_budget_send_timeout_releases_budget() {
        let budget = Arc::new(BodyBudget::new(8, 8));
        let body = read_body_over_budget(&budget, Duration::from_millis(50)).await;
        assert_eq!(budget.total.available_permits(), 3);

        // The part that was read is freed with its budget if it's not sent in time
        sleep(Duration::from_millis(200)).await;
        assert_eq!(budget.total.available_permits(), 8);
        assert!(body.collect().await.is_err());
    }

    #[tokio::test]
    async fn test_read_body_no_budget_does_not_wait() {
        // Without any budget left in total or for the client, the body is returned as-is
        // without waiting for its data
        for (total, per_client) in [(0, 10), (10, 0)] {
            let budget = Arc::new(BodyBudget::new(total, per_client));
            let read = read_body(
                Body::new(StalledBody(None, 5)),
                5,
                budget.permit(CLIENT),
                Duration::from_secs(10),
            );
            let Ok(Ok(Err(body))) = timeout(Duration::from_secs(1), read).await else {
                panic!("the body should be returned at once");
            };
            assert_eq!(body.size_hint().exact(), Some(5));
        }

        // Empty bodies don't need any budget, so they're still buffered
        let budget = Arc::new(BodyBudget::new(0, 0));
        let read = read_body(
            Body::empty(),
            0,
            budget.permit(CLIENT),
            Duration::from_secs(10),
        );
        let Ok(Ok(body)) = read.await else {
            panic!("the body should be buffered");
        };
        assert!(body.is_empty());
    }

    #[test]
    fn test_body_budget_per_client() {
        let budget = Arc::new(BodyBudget::new(100, 20));
        let a = IpAddr::from([192, 0, 2, 1]);
        let b = IpAddr::from([198, 51, 100, 1]);

        let mut p1 = budget.permit(a);
        assert!(p1.grow(15));
        // Client A can't go over its share
        let mut p2 = budget.permit(a);
        assert!(!p2.grow(10));
        assert!(p2.grow(5));
        // Other clients are not affected
        let mut p3 = budget.permit(b);
        assert!(p3.grow(20));
        assert!(!budget.permit(b).grow(1));
        assert_eq!(budget.total.available_permits(), 60);

        drop((p1, p2, p3));
        assert_eq!(budget.total.available_permits(), 100);
        assert!(budget.clients.lock().unwrap().is_empty());
    }

    #[test]
    fn test_client_addr() {
        for (remote, client) in [
            (None, "0.0.0.0"),
            (Some("192.0.2.1"), "192.0.2.1"),
            (Some("::ffff:192.0.2.1"), "192.0.2.1"),
            (Some("2001:db8:1:2:3:4:5:6"), "2001:db8:1:2::"),
        ] {
            let mut request = Request::new(Body::empty());
            if let Some(v) = remote {
                request
                    .extensions_mut()
                    .insert(RemoteAddr(v.parse().unwrap()));
            }
            assert_eq!(client_addr(&request), client.parse::<IpAddr>().unwrap());
        }
    }

    /// Body that declares its size, but sends only the given data and then stalls
    struct StalledBody(Option<Bytes>, u64);

    impl http_body::Body for StalledBody {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            self: Pin<&mut Self>,
            _cx: &mut task::Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            self.get_mut()
                .0
                .take()
                .map_or(Poll::Pending, |x| Poll::Ready(Some(Ok(Frame::data(x)))))
        }

        fn size_hint(&self) -> SizeHint {
            SizeHint::with_exact(self.1)
        }
    }

    #[tokio::test]
    async fn test_handler_client_cannot_starve_others() {
        let addr = spawn_fake_backend(FakeBackendBehavior::Drop).await;

        let bm = new_backend_manager();
        bm.set_config(
            new_config(&[backend_conf("main", &format!("http://{addr}"))], None),
            false,
        )
        .await
        .unwrap();

        let mut state = new_state(true, 1024);
        state.backend_manager = bm;
        state.retry_attempts = 2;
        state.body_buffer_budget = Arc::new(BodyBudget::new(100, 40));
        let state = Arc::new(state);
        let budget = state.body_buffer_budget.clone();

        let attacker = IpAddr::from([192, 0, 2, 1]);
        let request = |client: IpAddr, body: Body| {
            let mut request = Request::builder()
                .uri("/")
                .header(HOST, "example.com")
                .body(body)
                .unwrap();
            request.extensions_mut().insert(RemoteAddr(client));
            request
        };

        // Uploads that declare the maximum size but send nothing don't take any budget
        let mut uploads = (0..50)
            .map(|_| {
                let request = request(attacker, Body::new(StalledBody(None, 1024)));
                tokio::spawn(handler(State(state.clone()), request))
            })
            .collect::<Vec<_>>();
        sleep(Duration::from_millis(50)).await;
        assert_eq!(budget.total.available_permits(), 100);

        // Buffered responses that the attacker doesn't read count against its share
        let responses = [
            buffer_response(&state, Response::new(Body::from(vec![0; 30])), attacker).await,
            buffer_response(&state, Response::new(Body::from(vec![0; 30])), attacker).await,
        ];
        assert_eq!(budget.total.available_permits(), 70);

        // So do stalled uploads, but only for the data they've sent, and up to the share
        uploads.extend((0..20).map(|_| {
            let body = StalledBody(Some(Bytes::from_static(b"x")), 1024);
            let request = request(attacker, Body::new(body));
            tokio::spawn(handler(State(state.clone()), request))
        }));
        sleep(Duration::from_millis(50)).await;
        assert_eq!(budget.total.available_permits(), 60);

        // Requests from other clients are still buffered and retried
        let victim = request(
            IpAddr::from([198, 51, 100, 1]),
            Body::from(Bytes::from_static(b"payload")),
        );
        let (response, ctx) = REQUEST_CONTEXT
            .scope(std::cell::RefCell::new(RequestContext::default()), async {
                let r = handler(State(state.clone()), victim).await;
                (r, REQUEST_CONTEXT.with(|x| x.borrow().clone()))
            })
            .await;
        assert!(ctx.request_body_buffered);
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);

        for x in uploads {
            x.abort();
        }
        drop(responses);
    }

    #[tokio::test]
    async fn test_buffer_response_respects_budget() {
        let mut state = new_state(true, 1024 * 1024);
        state.body_buffer_budget = Arc::new(BodyBudget::new(300_000, 300_000));
        let budget = state.body_buffer_budget.clone();
        let payload = Bytes::from((0..=u8::MAX).cycle().take(200_000).collect::<Vec<_>>());

        // The first body fits into the budget and is buffered
        let r1 = buffer_response(&state, Response::new(Body::from(payload.clone())), CLIENT).await;
        assert_eq!(budget.total.available_permits(), 100_000);
        assert_eq!(r1.body().size_hint().exact(), Some(200_000));

        // The second one doesn't fit while the first one is held, so it's passed through
        let r2 = buffer_response(&state, Response::new(Body::from(payload.clone())), CLIENT).await;
        assert_eq!(budget.total.available_permits(), 100_000);
        let body = r2.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body, payload);

        // The buffered body is sent in chunks and releases the budget when done
        let mut body = r1.into_body();
        let mut received = Vec::new();
        while let Some(frame) = body.frame().await {
            let data = frame.unwrap().into_data().unwrap();
            assert!(data.len() <= BUFFERED_BODY_CHUNK_SIZE);
            received.extend_from_slice(&data);
        }
        assert_eq!(received, payload);
        assert_eq!(budget.total.available_permits(), 300_000);
    }

    #[tokio::test]
    async fn test_buffer_response_empty_body() {
        let mut state = new_state(true, 1024);
        state.body_buffer_budget = Arc::new(BodyBudget::new(8, 8));

        let response = buffer_response(&state, Response::new(Body::empty()), CLIENT).await;

        // An empty body reports its end upfront and doesn't hold the budget
        assert!(response.body().is_end_stream());
        assert_eq!(response.body().size_hint().exact(), Some(0));
        assert_eq!(state.body_buffer_budget.total.available_permits(), 8);
    }

    #[tokio::test]
    async fn test_handler_request_budget_released_before_buffering_response() {
        let addr = spawn_fake_backend(FakeBackendBehavior::Respond).await;

        let bm = new_backend_manager();
        bm.set_config(
            new_config(&[backend_conf("main", &format!("http://{addr}"))], None),
            false,
        )
        .await
        .unwrap();

        // The request (7 bytes) and the response (5 bytes) each fit into the budget,
        // but not both at the same time
        let mut state = new_state(true, 1024);
        state.backend_manager = bm;
        state.request_body_buffer = true;
        state.body_buffer_budget = Arc::new(BodyBudget::new(10, 10));
        let state = Arc::new(state);

        let request = Request::builder()
            .uri("/")
            .header(HOST, "example.com")
            .body(Body::from(Bytes::from_static(b"payload")))
            .unwrap();

        let (response, ctx) = REQUEST_CONTEXT
            .scope(std::cell::RefCell::new(RequestContext::default()), async {
                let r = handler(State(state.clone()), request).await;
                (r, REQUEST_CONTEXT.with(|x| x.borrow().clone()))
            })
            .await;

        assert!(ctx.request_body_buffered);
        assert!(ctx.response_body_buffered);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"hello");
        assert_eq!(state.body_buffer_budget.total.available_permits(), 10);
    }

    #[tokio::test]
    async fn test_buffer_response_send_timeout_releases_budget() {
        let mut state = new_state(true, 1024);
        state.body_buffer_budget = Arc::new(BodyBudget::new(8, 8));
        state.response_body_send_timeout = Duration::from_millis(50);
        let budget = state.body_buffer_budget.clone();

        let response = buffer_response(
            &state,
            Response::new(Body::from(Bytes::from_static(b"hello"))),
            CLIENT,
        )
        .await;
        assert_eq!(budget.total.available_permits(), 3);

        // The client doesn't read the body, so it's released after the timeout
        sleep(Duration::from_millis(200)).await;
        assert_eq!(budget.total.available_permits(), 8);
        assert!(response.into_body().collect().await.is_err());
    }

    #[tokio::test]
    async fn test_handler_request_not_buffered_over_budget() {
        let addr = spawn_fake_backend(FakeBackendBehavior::Drop).await;

        for (budget, buffered) in [(1024, true), (4, false)] {
            let bm = new_backend_manager();
            bm.set_config(
                new_config(&[backend_conf("main", &format!("http://{addr}"))], None),
                false,
            )
            .await
            .unwrap();

            let mut state = new_state(false, 1024);
            state.backend_manager = bm;
            state.request_body_buffer = true;
            state.body_buffer_budget = Arc::new(BodyBudget::new(budget, budget));
            let state = Arc::new(state);

            let request = Request::builder()
                .uri("/")
                .header(HOST, "example.com")
                .body(Body::from(Bytes::from_static(b"payload")))
                .unwrap();

            let ctx = REQUEST_CONTEXT
                .scope(std::cell::RefCell::new(RequestContext::default()), async {
                    handler(State(state.clone()), request).await;
                    REQUEST_CONTEXT.with(|x| x.borrow().clone())
                })
                .await;

            assert_eq!(ctx.request_body_buffered, buffered);
            assert_eq!(state.body_buffer_budget.total.available_permits(), budget);
        }
    }

    #[tokio::test]
    async fn test_handler_missing_authority_returns_bad_request() {
        let state = Arc::new(new_state(false, 1024));
        let request = Request::builder().uri("/").body(Body::empty()).unwrap();

        let response = handler(State(state), request).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(matches!(
            response.extensions().get::<ErrorCause>(),
            Some(ErrorCause::NoAuthority)
        ));
    }

    #[tokio::test]
    async fn test_handler_backend_not_ready_returns_service_unavailable() {
        let state = Arc::new(new_state(false, 1024));
        let request = Request::builder()
            .uri("/")
            .header(HOST, "example.com")
            .body(Body::empty())
            .unwrap();

        let response = handler(State(state), request).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(matches!(
            response.extensions().get::<ErrorCause>(),
            Some(ErrorCause::ServiceNotReady)
        ));
    }

    #[tokio::test]
    async fn test_handler_no_healthy_backends_returns_service_unavailable() {
        let bm = new_backend_manager();
        bm.set_config(
            new_config(&[], Some(&[backend_conf("fallback", "http://127.0.0.1:1")])),
            false,
        )
        .await
        .unwrap();

        let mut state = new_state(false, 1024);
        state.backend_manager = bm;
        let state = Arc::new(state);

        let request = Request::builder()
            .uri("/")
            .header(HOST, "example.com")
            .body(Body::empty())
            .unwrap();

        let response = handler(State(state), request).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(matches!(
            response.extensions().get::<ErrorCause>(),
            Some(ErrorCause::NoHealthyBackends)
        ));
    }

    #[tokio::test]
    async fn test_handler_backend_request_error_returns_bad_gateway() {
        let addr = spawn_fake_backend(FakeBackendBehavior::Drop).await;

        let bm = new_backend_manager();
        bm.set_config(
            new_config(&[backend_conf("main", &format!("http://{addr}"))], None),
            false,
        )
        .await
        .unwrap();

        let mut state = new_state(false, 1024);
        state.backend_manager = bm;
        let state = Arc::new(state);

        let request = Request::builder()
            .uri("/")
            .header(HOST, "example.com")
            .body(Body::empty())
            .unwrap();

        let response = handler(State(state), request).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(matches!(
            response.extensions().get::<ErrorCause>(),
            Some(ErrorCause::BackendRequestError(_))
        ));
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"Backend request error");
    }

    #[tokio::test]
    async fn test_handler_backend_timeout_returns_gateway_timeout() {
        let addr = spawn_fake_backend(FakeBackendBehavior::StallBody).await;

        let bm = new_backend_manager();
        bm.set_config(
            new_config(&[backend_conf("main", &format!("http://{addr}"))], None),
            false,
        )
        .await
        .unwrap();

        let mut state = new_state(true, 1024);
        state.backend_manager = bm;
        state.response_body_timeout = Duration::from_millis(50);
        let state = Arc::new(state);

        let request = Request::builder()
            .uri("/")
            .header(HOST, "example.com")
            .body(Body::empty())
            .unwrap();

        let response = handler(State(state), request).await;
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert!(matches!(
            response.extensions().get::<ErrorCause>(),
            Some(ErrorCause::BackendTimeout)
        ));
    }

    #[tokio::test]
    async fn test_handler_backend_body_error_returns_bad_gateway() {
        let addr = spawn_fake_backend(FakeBackendBehavior::TruncateBody).await;

        let bm = new_backend_manager();
        bm.set_config(
            new_config(&[backend_conf("main", &format!("http://{addr}"))], None),
            false,
        )
        .await
        .unwrap();

        let mut state = new_state(true, 1024);
        state.backend_manager = bm;
        let state = Arc::new(state);

        let request = Request::builder()
            .uri("/")
            .header(HOST, "example.com")
            .body(Body::empty())
            .unwrap();

        let response = handler(State(state), request).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(matches!(
            response.extensions().get::<ErrorCause>(),
            Some(ErrorCause::BackendBodyError(_))
        ));
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"Backend body error");
    }

    /// Writes an HTTP/2 frame
    async fn h2_write_frame(
        stream: &mut TcpStream,
        typ: u8,
        flags: u8,
        id: u32,
        payload: &[u8],
    ) -> std::io::Result<()> {
        let mut buf = u32::try_from(payload.len()).unwrap().to_be_bytes()[1..].to_vec();
        buf.extend_from_slice(&[typ, flags]);
        buf.extend_from_slice(&id.to_be_bytes());
        buf.extend_from_slice(payload);
        stream.write_all(&buf).await
    }

    /// Reads an HTTP/2 frame: type, flags, stream ID & payload
    async fn h2_read_frame(stream: &mut TcpStream) -> (u8, u8, u32, Vec<u8>) {
        let mut head = [0u8; 9];
        stream.read_exact(&mut head).await.unwrap();
        let len = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
        let id = u32::from_be_bytes([head[5], head[6], head[7], head[8]]) & 0x7FFF_FFFF;
        let mut payload = vec![0; len];
        stream.read_exact(&mut payload).await.unwrap();
        (head[3], head[4], id, payload)
    }

    /// Encodes the header block of an HTTP/2 GET request with the given `:path`, as literal header
    /// fields without indexing, with new names (RFC 7541 6.2.2) and without Huffman coding
    fn h2_get_headers(path: &str) -> Vec<u8> {
        fn push_string(block: &mut Vec<u8>, v: &str) {
            // 7-bit length prefix
            block.push(u8::try_from(v.len()).ok().filter(|x| *x < 127).unwrap());
            block.extend_from_slice(v.as_bytes());
        }

        let mut block = vec![];
        for (name, value) in [
            (":method", "GET"),
            (":scheme", "https"),
            (":authority", "foo.bar"),
            (":path", path),
        ] {
            block.push(0);
            push_string(&mut block, name);
            push_string(&mut block, value);
        }

        block
    }

    /// Serves the router on a random port
    async fn serve(router: Router) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = ic_bn_lib::http::Server::new(
            ic_bn_lib::network::Addr::Tcp(addr),
            router,
            ic_bn_lib::http::server::ServerOptions::default(),
            ic_bn_lib::http::server::metrics::Metrics::new(&Registry::new()),
            None,
        );

        tokio::spawn(async move {
            server
                .serve_with_listener(listener.into(), CancellationToken::new())
                .await
                .unwrap();
        });

        addr
    }

    /// Serves the load balancer with a backend.
    /// Returns its address & the counters of the requests that reach its router and the backend
    /// (other than the health checks).
    async fn serve_load_balancer() -> (SocketAddr, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let backend_hits = Arc::new(AtomicUsize::new(0));
        let hits = backend_hits.clone();
        let backend_addr = serve(
            Router::new()
                .route("/health", axum::routing::get(|| async { "OK" }))
                .fallback(move || {
                    hits.fetch_add(1, Ordering::SeqCst);
                    async { "backend" }
                }),
        )
        .await;

        let bm = new_backend_manager();
        bm.set_config(
            new_config(
                &[backend_conf("main", &format!("http://{backend_addr}"))],
                None,
            ),
            false,
        )
        .await
        .unwrap();

        // A layer around the router counts the requests that reach it
        let cli = Cli::parse_from(["", "--config-path", "foo"]);
        let router_hits = Arc::new(AtomicUsize::new(0));
        let hits = router_hits.clone();
        let router = setup_axum_router(&cli, None, bm, None, &Registry::new(), None)
            .unwrap()
            .layer(axum::middleware::from_fn(
                move |request: Request, next: axum::middleware::Next| {
                    hits.fetch_add(1, Ordering::SeqCst);
                    next.run(request)
                },
            ));

        (serve(router).await, router_hits, backend_hits)
    }

    /// HTTP/2 requests whose `:path` isn't an absolute path are rejected by the HTTP server
    /// before they reach the router (and so the WAF & the other middleware), and are never
    /// forwarded to a backend, which would get them as an absolute-form or another request target.
    /// A client can send any `:path`, but `http` & `hyper` don't build such requests,
    /// so the frames are written by hand.
    #[tokio::test]
    async fn test_h2_invalid_request_targets_never_reach_backend() {
        // Frame types & flags (RFC 9113 section 6)
        const HEADERS: u8 = 0x1;
        const RST_STREAM: u8 = 0x3;
        const SETTINGS: u8 = 0x4;
        const PING: u8 = 0x6;
        const ACK: u8 = 0x1;
        const END_STREAM_AND_HEADERS: u8 = 0x5;
        // `:status` 200 & 400, indexed fields 8 & 12 of the HPACK static table (RFC 7541 appendix A)
        const STATUS_200: u8 = 0x88;
        const STATUS_400: u8 = 0x8C;

        #[derive(Debug, PartialEq)]
        enum Outcome {
            Served,
            BadRequest,
            Reset,
        }

        let (addr, router_hits, backend_hits) = serve_load_balancer().await;

        // `:path`s and their possible outcomes
        let cases: &[(&str, &[Outcome])] = &[
            ("/admin", &[Outcome::Served]),
            // `http` doesn't parse these as a path (since 1.4.1), so `h2` resets the stream.
            // Otherwise the server rejects them.
            (
                "http://other.host/admin",
                &[Outcome::Reset, Outcome::BadRequest],
            ),
            ("@other.host/admin", &[Outcome::Reset, Outcome::BadRequest]),
            ("admin", &[Outcome::Reset, Outcome::BadRequest]),
            // `http` reports the path of these as `/` or `*`
            ("?admin", &[Outcome::BadRequest]),
            ("*", &[Outcome::BadRequest]),
        ];

        let mut client = TcpStream::connect(addr).await.unwrap();
        timeout(Duration::from_secs(10), async {
            client
                .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
                .await
                .unwrap();
            h2_write_frame(&mut client, SETTINGS, 0, 0, &[])
                .await
                .unwrap();

            for (i, (path, expected)) in cases.iter().enumerate() {
                let id = u32::try_from(2 * i + 1).unwrap();
                let router_before = router_hits.load(Ordering::SeqCst);
                let backend_before = backend_hits.load(Ordering::SeqCst);
                let block = h2_get_headers(path);
                h2_write_frame(&mut client, HEADERS, END_STREAM_AND_HEADERS, id, &block)
                    .await
                    .unwrap();

                // Wait for the response or the reset of the stream
                let outcome = loop {
                    let (typ, flags, stream, payload) = h2_read_frame(&mut client).await;
                    match typ {
                        SETTINGS | PING if flags & ACK == 0 => {
                            let payload = if typ == PING { &payload[..] } else { &[] };
                            h2_write_frame(&mut client, typ, ACK, 0, payload)
                                .await
                                .unwrap();
                        }
                        HEADERS if stream == id && payload[0] == STATUS_200 => {
                            break Outcome::Served;
                        }
                        HEADERS if stream == id && payload[0] == STATUS_400 => {
                            break Outcome::BadRequest;
                        }
                        HEADERS if stream == id => panic!("{path}: unexpected status"),
                        RST_STREAM if stream == id => break Outcome::Reset,
                        _ => {}
                    }
                };

                assert!(expected.contains(&outcome), "{path}: {outcome:?}");
                let reached = usize::from(outcome == Outcome::Served);
                assert_eq!(
                    router_hits.load(Ordering::SeqCst) - router_before,
                    reached,
                    "{path}"
                );
                assert_eq!(
                    backend_hits.load(Ordering::SeqCst) - backend_before,
                    reached,
                    "{path}"
                );
            }
        })
        .await
        .expect("HTTP/2 requests timed out");

        assert_eq!(backend_hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_handler_request_body_buffer_timeout_returns_request_timeout() {
        let bm = new_backend_manager();
        bm.set_config(
            new_config(&[], Some(&[backend_conf("fallback", "http://127.0.0.1:1")])),
            false,
        )
        .await
        .unwrap();

        let mut state = new_state(false, 1024);
        state.backend_manager = bm;
        state.request_body_buffer = true;
        state.request_body_timeout = Duration::from_millis(50);
        let state = Arc::new(state);

        // A body that reports a known, tiny exact size (via `Limited`'s own size-hint logic, so
        // that `handler()` decides to buffer it) but never actually yields any data, so buffering
        // it genuinely times out. The duplex's other end is kept alive and never written to, so
        // reads on `client` stall forever instead of hitting EOF.
        let (client, _server) = tokio::io::duplex(4);
        let stream = ReaderStream::new(client);
        let body = Body::new(Limited::new(Body::from_stream(stream), 0));

        let request = Request::builder()
            .uri("/")
            .header(HOST, "example.com")
            .body(body)
            .unwrap();

        let response = handler(State(state), request).await;
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        assert!(matches!(
            response.extensions().get::<ErrorCause>(),
            Some(ErrorCause::RequestBodyBufferTimeout)
        ));
    }
}
