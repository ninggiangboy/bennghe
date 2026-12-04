// SPDX-License-Identifier: AGPL-3.0-only
//! A small HTTPS download that follows redirects and hands the body over chunk by chunk.
use std::{sync::Arc, time::Duration};

use anyhow::{Context, bail};
use http_body_util::{BodyExt, Empty};
use hyper::{Request, body::Bytes, header};
use hyper_util::rt::TokioIo;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
};
use tokio_rustls::TlsConnector;

use crate::config::Server;

const MAX_REDIRECTS: usize = 5;
const CHUNK_TIMEOUT: Duration = Duration::from_secs(60);

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

async fn open(server: &Server, tls: &Arc<rustls::ClientConfig>) -> anyhow::Result<Box<dyn Stream>> {
    let tcp = tokio::time::timeout(CHUNK_TIMEOUT, TcpStream::connect((server.host.as_str(), server.port)))
        .await
        .context("connecting timed out")??;
    if !server.tls {
        return Ok(Box::new(tcp));
    }
    let name = rustls::pki_types::ServerName::try_from(server.host.clone()).context("invalid host name")?;
    Ok(Box::new(TlsConnector::from(tls.clone()).connect(name, tcp).await?))
}

/// Streams `url` into `sink`, refusing bodies larger than `limit`. Every hop must be HTTPS (or
/// this machine); integrity comes from the release signature, not from the transport.
pub async fn download(
    url: &str,
    tls: &Arc<rustls::ClientConfig>,
    limit: u64,
    mut sink: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> anyhow::Result<()> {
    let mut url = url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        let server = Server::parse(&url)?;
        let io = TokioIo::new(open(&server, tls).await?);
        let (mut sender, connection) = hyper::client::conn::http1::handshake::<_, Empty<Bytes>>(io).await?;
        tokio::spawn(connection);
        let request = Request::get(server.path.as_str())
            .header(header::HOST, server.authority.as_str())
            .header(header::USER_AGENT, "bennghe-agent")
            .header(header::ACCEPT, "application/octet-stream")
            .body(Empty::<Bytes>::new())?;
        let response = tokio::time::timeout(CHUNK_TIMEOUT, sender.send_request(request)).await.context("no answer")??;
        let status = response.status();
        if status.is_redirection() {
            let location = response.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()).context("redirect without a target")?;
            url = if location.starts_with('/') {
                let scheme = if server.tls { "https" } else { "http" };
                format!("{scheme}://{}{location}", server.authority)
            } else {
                // Never follow a downgrade from HTTPS to plain HTTP.
                if server.tls && !location.starts_with("https://") {
                    bail!("refusing a redirect away from HTTPS");
                }
                location.to_owned()
            };
            continue;
        }
        if !status.is_success() {
            bail!("the server answered {status} for the download");
        }
        let mut body = response.into_body();
        let mut received = 0u64;
        while let Some(frame) = tokio::time::timeout(CHUNK_TIMEOUT, body.frame()).await.context("the download stalled")? {
            if let Ok(data) = frame?.into_data() {
                received += data.len() as u64;
                if received > limit {
                    bail!("the download is larger than {limit} bytes");
                }
                sink(&data)?;
            }
        }
        return Ok(());
    }
    bail!("too many redirects")
}
