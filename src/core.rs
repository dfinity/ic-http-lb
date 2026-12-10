use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{Context, Error};
use axum::{Router, body::Body};
use ic_bn_lib::{
    dns::{Options as DnsOptions, resolvers::Resolver},
    http::{
        self as bnhttp, ClientHttp, HyperClient, HyperClientLeastLoaded, ReqwestClient,
        ServerBuilder, client::ClientOptions, middleware::waf::WafLayer, redirect_to_https,
        server::metrics::Metrics,
    },
    rustls,
    tasks::TaskManager,
    tls::{prepare_client_config, verify::NoopServerCertVerifier},
    vector::{VectorOptions, client::Vector},
};
use prometheus::Registry;
use tokio::{
    select,
    signal::{
        ctrl_c,
        unix::{SignalKind, signal},
    },
};
use tracing::warn;
use tracing_core::LevelFilter;
use tracing_subscriber::reload::Handle;

use crate::{
    api::setup_api_axum_router, backend::BackendManager, cli::Cli, metrics,
    routing::setup_axum_router, tls,
};

pub const SERVICE_NAME: &str = "ic_http_lb";
pub const AUTHOR_NAME: &str = "Boundary Node Team <boundary-nodes@dfinity.org>";

// Store env/hostname in statics so that we don't have to clone them
pub static ENV: OnceLock<String> = OnceLock::new();
pub static HOSTNAME: OnceLock<String> = OnceLock::new();

/// Options for the Hyper clients that send the requests to the backends and the health checks.
///
/// Since ic-bn-lib 0.12 their total timeout (`--http-client-timeout`) also covers the response
/// body, so it would cut off any proxied response that takes longer than that to reach the client,
/// e.g. a big download to a slow client or a long-lived event stream. So it's not applied to them,
/// and a stalled response body is cut off by the per-read timeout (`--http-client-timeout-read`).
/// The wait for the response headers isn't limited either, as before 0.12: it includes sending
/// a streamed request body, and a request that timed out could be retried even though the backend
/// might have processed it. The health checks have their own timeout.
fn backend_client_options(opts: ClientOptions) -> ClientOptions {
    ClientOptions {
        timeout: Duration::MAX,
        ..opts
    }
}

#[allow(clippy::too_many_lines)]
pub async fn main(
    cli: &Cli,
    log_handle: Handle<LevelFilter, tracing_subscriber::Registry>,
) -> Result<(), Error> {
    let _ = ic_bn_lib::rustls::crypto::aws_lc_rs::default_provider().install_default();

    ENV.set(cli.misc.env.clone()).unwrap();
    HOSTNAME.set(cli.misc.hostname.clone()).unwrap();

    let mut tasks = TaskManager::new();
    let registry = Registry::new_custom(Some(SERVICE_NAME.to_string()), None)
        .context("unable to create Prometheus registry")?;

    // Create HTTP client to talk to the backends
    let mut http_client_opts: ClientOptions = (&cli.http_client).into();
    let mut http_client_tls_config = prepare_client_config(&[&rustls::version::TLS13]);

    // Disable TLS certificate verification if instructed
    if cli
        .network
        .network_http_client_insecure_bypass_tls_verification
    {
        http_client_tls_config
            .dangerous()
            .set_certificate_verifier(Arc::new(NoopServerCertVerifier::default()));
    }

    http_client_opts.tls_config = Some(http_client_tls_config);

    let dns_opts: DnsOptions = (&cli.dns).into();
    let resolver = Resolver::new(dns_opts).context("unable to create DNS resolver")?;

    let http_client_reqwest = Arc::new(
        ReqwestClient::new(http_client_opts.clone(), Some(resolver.clone()))
            .context("unable to setup HTTP client")?,
    );

    let http_client_opts = backend_client_options(http_client_opts);
    let http_client: Arc<dyn ClientHttp<Body>> = if cli.network.network_http_client_count > 1 {
        Arc::new(HyperClientLeastLoaded::new(
            http_client_opts,
            resolver,
            cli.network.network_http_client_count as usize,
            Some(&registry),
        ))
    } else {
        Arc::new(HyperClient::new(http_client_opts, resolver))
    };

    // Setup Vector
    let vector = if cli.log.vector.log_vector_url.is_some() {
        let opts =
            VectorOptions::try_from(&cli.log.vector).context("unable to parse Vector options")?;

        Some(Arc::new(Vector::new(
            opts,
            http_client_reqwest.clone(),
            "http",
            &registry,
        )))
    } else {
        None
    };

    // Setup backend routing
    let backend_manager = Arc::new(BackendManager::new(
        http_client.clone(),
        cli.config.config_path.clone(),
        cli.health.health_check_interval,
        cli.health.health_check_timeout,
        &registry,
    ));

    // Setup WAF
    let waf_layer = if cli.waf.waf_enable {
        let v = WafLayer::new_from_cli(&cli.waf, Some(http_client_reqwest.clone()))
            .context("unable to create WAF layer")?;

        // Run background poller
        tasks.add("waf", Arc::new(v.clone()));
        Some(v)
    } else {
        None
    };

    // Setup API router if configured
    let axum_router_api = if cli.api.api_hostname.is_some() || cli.api.api_listen.is_some() {
        Some(
            setup_api_axum_router(cli, backend_manager.clone(), log_handle, waf_layer.clone())
                .context("unable to setup API Axum Router")?,
        )
    } else {
        None
    };

    let axum_router = setup_axum_router(
        cli,
        axum_router_api.clone(),
        backend_manager.clone(),
        vector.clone(),
        &registry,
        waf_layer,
    )
    .context("unable to create Axum Router")?;

    // HTTP server metrics
    let http_metrics = Metrics::new(&registry);

    // Set up HTTP router (redirecting to HTTPS or serving all endpoints)
    let axum_router_http = if cli.listen.listen_insecure_serve_http_only {
        axum_router.clone()
    } else {
        Router::new().fallback(redirect_to_https)
    };

    let server_http = Arc::new(
        ServerBuilder::new(axum_router_http)
            .listen_tcp(cli.listen.listen_http)
            .with_options((&cli.http_server).into())
            .with_metrics(http_metrics.clone())
            .build()
            .context("unable to build HTTP server")?,
    );
    tasks.add("server_http", server_http);

    // Start API server if configured
    if let (Some(listen), Some(router)) = (cli.api.api_listen, axum_router_api) {
        let server_api = Arc::new(
            ServerBuilder::new(router)
                .listen_tcp(listen)
                .with_options((&cli.http_server).into())
                .with_metrics(http_metrics.clone())
                .build()
                .context("unable to build API HTTP server")?,
        );

        tasks.add("server_api", server_api);
    }

    // Start metrics server if configured
    if let Some(addr) = cli.listen.listen_metrics {
        let router = metrics::setup(&registry, &mut tasks);

        let srv = Arc::new(
            bnhttp::ServerBuilder::new(router)
                .listen_tcp(addr)
                .with_options((&cli.http_server).into())
                .with_metrics(http_metrics.clone())
                .build()
                .context("unable to create metrics HTTP server")?,
        );

        tasks.add("metrics_server", srv);
    }

    // Create HTTPS server
    if !cli.listen.listen_insecure_serve_http_only {
        // Prepare TLS related stuff
        let rustls_cfg = tls::setup(cli, &mut tasks, &registry)
            .await
            .context("unable to setup TLS")?;

        let server_https = Arc::new(
            ServerBuilder::new(axum_router)
                .listen_tcp(cli.listen.listen_https)
                .with_options((&cli.http_server).into())
                .with_metrics(http_metrics)
                .with_rustls_config(rustls_cfg)
                .build()
                .context("unable to build HTTP server")?,
        );

        tasks.add("server_https", server_https);
    }

    // Load the initial config
    backend_manager
        .load_config()
        .await
        .context("unable to load backends config")?;
    tasks.add("backend_manager", backend_manager);

    // Run background tasks
    tasks.start();

    // Wait for the shutdown
    warn!("Started");
    let mut sig = signal(SignalKind::terminate()).context("unable to listen for SIGTERM")?;
    select! {
        _ = sig.recv() => {}
        _ = ctrl_c() => {}
    }

    warn!("Shutdown signal received");
    tasks.stop().await;

    // Vector should stop last to ensure that all requests are finished & flushed
    if let Some(v) = vector {
        v.stop().await;
    }

    warn!("Shutdown complete");
    Ok(())
}

#[cfg(test)]
mod test {
    use std::net::SocketAddr;

    use axum::body::to_bytes;
    use http::Request;
    use ic_bn_lib::http::Error as HttpError;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        time::{sleep, timeout},
    };

    use super::*;

    /// Spawns an HTTP/1.1 backend that sends the headers of a 10-byte response right away,
    /// and then one byte of the body every `interval`
    async fn spawn_trickling_backend(interval: Duration) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        let mut chunk = [0u8; 512];
                        match socket.read(&mut chunk).await {
                            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                            _ => return,
                        }
                    }

                    let head = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n";
                    if socket.write_all(head).await.is_err() {
                        return;
                    }

                    for _ in 0..10 {
                        sleep(interval).await;
                        if socket.write_all(b"x").await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        addr
    }

    /// Fetches the response body from the backend with a client created with the given options
    async fn fetch(opts: ClientOptions, addr: SocketAddr) -> Result<bytes::Bytes, HttpError> {
        let client = HyperClient::<Body>::new(opts, Resolver::default());
        let req = Request::get(format!("http://{addr}/"))
            .body(Body::empty())
            .unwrap();
        let resp = client.execute(req).await?;

        let body = timeout(
            Duration::from_secs(5),
            to_bytes(resp.into_body(), usize::MAX),
        )
        .await
        .expect("reading the body must not hang");

        // Unwrap the nested `axum::Error`s down to the client's error
        body.map_err(|e| {
            let mut e = e.into_inner();
            while e.is::<axum::Error>() {
                e = e.downcast::<axum::Error>().unwrap().into_inner();
            }
            *e.downcast::<HttpError>().unwrap()
        })
    }

    #[tokio::test]
    async fn test_backend_client_options_timeouts() {
        // The body takes ~500ms to arrive, each byte well within the read timeout
        let addr = spawn_trickling_backend(Duration::from_millis(50)).await;
        let opts = ClientOptions {
            timeout: Duration::from_millis(200),
            timeout_read: Duration::from_secs(5),
            ..Default::default()
        };

        // The total timeout of the Hyper client would cut it off
        let err = fetch(opts.clone(), addr).await.unwrap_err();
        assert!(matches!(err, HttpError::BodyTimedOut), "{err:?}");

        // But it's not applied to the requests to the backends
        let body = fetch(backend_client_options(opts), addr).await.unwrap();
        assert_eq!(&body[..], b"xxxxxxxxxx");

        // While a body that stalls for longer than the read timeout is still cut off
        let addr = spawn_trickling_backend(Duration::from_secs(10)).await;
        let opts = ClientOptions {
            timeout: Duration::from_secs(60),
            timeout_read: Duration::from_millis(200),
            ..Default::default()
        };

        let err = fetch(backend_client_options(opts), addr).await.unwrap_err();
        assert!(matches!(err, HttpError::BodyTimedOut), "{err:?}");
    }
}
