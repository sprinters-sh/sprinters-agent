use mimalloc::MiMalloc;
use sprinters_agent::access::Provider;
use sprinters_agent::error::{Context, Error, Result};
use sprinters_agent::http::Client;
use sprinters_agent::s3::S3;
use sprinters_agent::service::Service;
use sprinters_agent::{address, log, token};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use tokio::net::TcpListener;

/// Link-local, as such addresses are never routed, so it can't clash with one the job needs. Not one that AWS uses.
const ADDRESS: &str = "169.254.31.85:31385";
const GITHUB: &str = "https://results-receiver.actions.githubusercontent.com";

/// The one of musl returns large blocks to Linux right away, which then has to provide and clear them again and again.
#[global_allocator]
static ALLOCATOR: MiMalloc = MiMalloc;

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        log!("{e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let setting = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let access_url = setting("CACHE_ACCESS_URL").ok_or_else(|| Error::new("CACHE_ACCESS_URL is missing"))?;
    let address = setting("AGENT_ADDRESS").unwrap_or_else(|| ADDRESS.to_owned());
    let address: SocketAddr = address.parse().context(|| address.clone())?;
    if let IpAddr::V4(ip) = address.ip()
        && ip.is_link_local()
    {
        address::add(ip)?;
    }

    let listener = TcpListener::bind(address).await.context(|| format!("listening on {address}"))?;
    let client = Client::new();
    let keys_url = setting("AGENT_GITHUB_KEYS_URL").unwrap_or_else(|| token::KEYS_URL.to_owned());
    let access = Provider::new(client.clone(), access_url, keys_url);
    let s3 = S3::new(client.clone(), setting("AGENT_S3_ENDPOINT"));
    let github = setting("AGENT_GITHUB_URL").unwrap_or_else(|| GITHUB.to_owned());
    let service = Service::new(access, client, s3, format!("http://{address}"), github);
    log!("Listening on {address}");
    sprinters_agent::serve(listener, Arc::new(service)).await;
    Ok(())
}
