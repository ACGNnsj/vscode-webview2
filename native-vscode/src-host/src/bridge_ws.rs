use crate::{
    eh_frame::{self, Frame},
    vsda,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{error::Error, io, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::{timeout, timeout_at, Instant},
};
use tokio_tungstenite::{
    accept_hdr_async_with_config,
    tungstenite::{
        handshake::server::{Request, Response},
        http::{header::ORIGIN, StatusCode},
        protocol::WebSocketConfig,
        Message,
    },
    WebSocketStream,
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const CONTROL_LIMIT: usize = 16 * 1024;

/// The browser and the extension host can be busy on a cold start (first ESM
/// compile, antivirus scan). Upstream sets no deadline here, so keep ours
/// generous instead of dropping a healthy connection.
pub const BRIDGE_BUDGET: Duration = Duration::from_secs(30);

#[derive(Debug, PartialEq, Eq)]
pub enum Role {
    Management,
    ExtensionHost,
}

// The tungstenite handshake API forces the large error response type.
#[allow(clippy::result_large_err)]
pub async fn accept<S: AsyncRead + AsyncWrite + Unpin>(
    io: S,
    origin: &str,
) -> Result<WebSocketStream<S>> {
    let max = eh_frame::MAX_PAYLOAD + eh_frame::HEADER_LEN;
    let config = WebSocketConfig::default()
        .max_message_size(Some(max))
        .max_frame_size(Some(max));
    let check_origin = |req: &Request, response: Response| {
        let mut origins = req.headers().get_all(ORIGIN).iter();
        if origins.next().and_then(|v| v.to_str().ok()) == Some(origin) && origins.next().is_none()
        {
            Ok(response)
        } else {
            Err(Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(None)
                .expect("fixed HTTP response"))
        }
    };
    Ok(timeout(
        BRIDGE_BUDGET,
        accept_hdr_async_with_config(io, check_origin, Some(config)),
    )
    .await??)
}

pub async fn authenticate<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    helper: Option<&vsda::Validator>,
    connection_token: &str,
    budget: Duration,
) -> Result<Role> {
    let deadline = Instant::now() + budget;
    timeout_at(deadline, async {
        let auth = control(socket, "auth").await?;
        let challenge = auth["data"].as_str().ok_or_else(invalid)?;
        let (issued_challenge, signed_data) = match helper {
            Some(helper) => {
                let reply = helper
                    .sign(
                        challenge,
                        deadline.saturating_duration_since(Instant::now()),
                    )
                    .await
                    .map_err(|error| io::Error::other(format!("VSDA helper failed: {error}")))?;
                (reply.challenge, reply.signature)
            }
            None => (challenge.to_owned(), connection_token.to_owned()),
        };
        let payload = serde_json::to_vec(
            &json!({"type":"sign", "data":issued_challenge, "signedData":signed_data}),
        )?;
        socket
            .send(Message::Binary(
                eh_frame::encode(Frame {
                    kind: 2,
                    id: 0,
                    ack: 0,
                    payload: &payload,
                })?
                .into(),
            ))
            .await?;
        let connect = control(socket, "connectionType").await?;
        let role = match connect["desiredConnectionType"].as_u64() {
            Some(1) => Role::Management,
            Some(2) => Role::ExtensionHost,
            _ => return Err(invalid().into()),
        };
        let signature = connect["signedData"].as_str().ok_or_else(invalid)?;
        // Match upstream: a connection token is an alternative to VSDA proof.
        // A plain challenge echo is never a credential.
        let verified = signature == connection_token
            || match helper {
                Some(helper) => {
                    helper
                        .validate(
                            &issued_challenge,
                            signature,
                            deadline.saturating_duration_since(Instant::now()),
                        )
                        .await?
                }
                None => false,
            };
        if !verified {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "connection signature rejected",
            )
            .into());
        }
        Ok(role)
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "client handshake stalled"))?
}

async fn control<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    kind: &str,
) -> Result<Value> {
    loop {
        match socket.next().await.transpose()? {
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "client closed the connection",
                )
                .into())
            }
            Some(Message::Binary(data)) if data.len() <= CONTROL_LIMIT + eh_frame::HEADER_LEN => {
                let (frame, remaining) = eh_frame::decode(&data)?.ok_or_else(invalid)?;
                if frame.kind != 2 || !remaining.is_empty() {
                    return Err(invalid().into());
                }
                let value: Value = serde_json::from_slice(frame.payload)?;
                return if value["type"].as_str() == Some(kind) {
                    Ok(value)
                } else {
                    Err(invalid().into())
                };
            }
            Some(Message::Ping(_)) => socket.flush().await?,
            Some(Message::Pong(_)) => (),
            _ => return Err(invalid().into()),
        }
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid extension host control message",
    )
}

#[cfg(windows)]
pub async fn serve_extension_host<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: WebSocketStream<S>,
    vendor: &std::path::Path,
) -> Result<()> {
    timeout(
        Duration::from_secs(5),
        socket.send(Message::Binary(
            eh_frame::encode(Frame {
                kind: 2,
                id: 0,
                ack: 0,
                payload: b"{}",
            })?
            .into(),
        )),
    )
    .await??;
    let crate::eh_pipe::ExtensionHost { pipe, mut child } =
        crate::eh_pipe::ExtensionHost::start(vendor, BRIDGE_BUDGET).await?;
    let result = crate::relay::run(socket, pipe).await;
    if child.try_wait()?.is_none() {
        timeout(Duration::from_secs(1), child.kill()).await??;
    }
    result
}
