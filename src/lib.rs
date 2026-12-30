//! Runs on the VM of a GitHub Actions job, next to GitHub's runner, and answers its clients in place of GitHub's service
//! for caches and artifacts. So far, it only keeps the caches in S3, and passes everything else on.

pub mod access;
pub mod address;
pub mod download;
pub mod error;
pub mod http;
pub mod log;
pub mod messages;
pub mod names;
pub mod proof;
pub mod s3;
pub mod service;
pub mod sign;
pub mod time;
pub mod token;
pub mod upload;
pub mod xml;

use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use service::Service;
use std::sync::Arc;
use tokio::net::TcpListener;

pub async fn serve(listener: TcpListener, service: Arc<Service>) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            // E.g. too many open files, which needs some time
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            continue;
        };
        _ = stream.set_nodelay(true);
        let service = service.clone();
        tokio::spawn(async move {
            let handler = service_fn(move |request| {
                let service = service.clone();
                async move { Ok::<_, std::convert::Infallible>(service.handle(request).await) }
            });
            // Fails when a client goes away, e.g. as its job was cancelled
            _ = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .serve_connection(TokioIo::new(stream), handler)
                .await;
        });
    }
}
