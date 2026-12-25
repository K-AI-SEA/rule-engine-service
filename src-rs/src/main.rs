use std::io::{Read, Write};
use std::net::{Ipv6Addr, TcpStream};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use hyper_util::server::graceful::GracefulShutdown;
use rule_engine::config::{Options, Settings};
use rule_engine::logic::Logic;
use rule_engine::store::{Store, abort_on_connect_failure};
use rule_engine::{api, telemetry};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};

fn port() -> u16 {
    let configured = std::env::var("ASPNETCORE_HTTP_PORTS").unwrap_or_default();
    configured.split(';').next().and_then(|p| p.trim().parse().ok()).unwrap_or(8080)
}

/// The container HEALTHCHECK: the image has no shell or curl, so the binary probes itself.
fn healthcheck() -> std::io::Result<bool> {
    let mut stream = TcpStream::connect(("localhost", port()))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut answer = [0; 12];
    stream.read_exact(&mut answer)?;
    Ok(answer.ends_with(b"200"))
}

async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    // More than one crypto provider may be linked, so TLS to Redis needs one named.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let options = Options::read(&Settings::load()?)?;
    let store = Store::new(&options).map_err(|e| e.0)?;
    // As the .NET service: no Redis at start is a failed start, unless the connection string says otherwise.
    if abort_on_connect_failure(&options.redis) {
        tokio::time::timeout(Duration::from_secs(10), store.ping())
            .await
            .map_err(|_| "cannot connect to Redis: timed out")?
            .map_err(|e| e.0)?;
    }
    let providers = telemetry::start()?;
    let logic = Arc::new(Logic::new(options, store));

    let listener = match TcpListener::bind((Ipv6Addr::UNSPECIFIED, port())).await {
        Ok(listener) => listener,
        Err(_) => TcpListener::bind(("0.0.0.0", port())).await?,
    };
    let server = auto::Builder::new(TokioExecutor::new());
    let graceful = GracefulShutdown::new();
    let (mut terminate, mut interrupt) = (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?);
    println!("info: listening on port {}", port());
    loop {
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(error) => {
                    eprintln!("warn: accept failed: {error}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
        };
        let _ = stream.set_nodelay(true);
        let logic = logic.clone();
        let service = service_fn(move |request| api::handle(logic.clone(), request));
        let connection = server.serve_connection(TokioIo::new(stream), service).into_owned();
        let connection = graceful.watch(connection);
        tokio::spawn(connection);
    }
    let _ = tokio::time::timeout(Duration::from_secs(20), graceful.shutdown()).await;
    if let Some(providers) = providers {
        providers.shutdown();
    }
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    if std::env::args().any(|a| a == "--healthcheck") {
        return if healthcheck().unwrap_or(false) { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    match serve().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}
