use crate::eh_frame::{HEADER_LEN, MAX_PAYLOAD};
use futures_util::{SinkExt, StreamExt};
use std::{error::Error, io};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::{tungstenite::Message, WebSocketStream};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

pub async fn run<S, P>(socket: WebSocketStream<S>, pipe: P) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    P: AsyncRead + AsyncWrite,
{
    let (mut send, mut recv) = socket.split();
    let (mut read, mut write) = tokio::io::split(pipe);
    let outbound = async {
        loop {
            let mut header = [0; HEADER_LEN];
            if read.read(&mut header[..1]).await? == 0 {
                send.close().await?;
                return Ok(());
            }
            read.read_exact(&mut header[1..]).await?;
            let [a, b, c, d] = [header[9], header[10], header[11], header[12]];
            let len = u32::from_be_bytes([a, b, c, d]) as usize;
            if len > MAX_PAYLOAD {
                return Err(
                    io::Error::new(io::ErrorKind::InvalidData, "oversized pipe frame").into(),
                );
            }
            let mut frame = header.to_vec();
            frame.resize(HEADER_LEN + len, 0);
            read.read_exact(&mut frame[HEADER_LEN..]).await?;
            send.send(Message::Binary(frame.into())).await?;
        }
    };
    let inbound = async {
        while let Some(message) = recv.next().await {
            match message? {
                Message::Binary(data) => write.write_all(&data).await?,
                Message::Close(_) => break,
                Message::Ping(_) | Message::Pong(_) => (),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "expected binary extension host data",
                    )
                    .into())
                }
            }
        }
        Ok(())
    };
    tokio::select! {
        result = outbound => result,
        result = inbound => result,
    }
}
