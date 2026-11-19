use std::io::{Error, ErrorKind, Result};

fn invalid() -> Error {
    Error::new(ErrorKind::InvalidData, "invalid management RPC header")
}

fn byte(input: &mut &[u8]) -> Result<u8> {
    let (&head, tail) = input.split_first().ok_or_else(invalid)?;
    *input = tail;
    Ok(head)
}

fn expect(input: &mut &[u8], expected: u8) -> Result<()> {
    if byte(input)? == expected {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn varint(input: &mut &[u8]) -> Result<u32> {
    let mut value = 0;
    for shift in [0, 7, 14, 21, 28] {
        let part = byte(input)?;
        if shift == 28 && part > 15 {
            return Err(invalid());
        }
        value |= u32::from(part & 127) << shift;
        if part < 128 {
            return Ok(value);
        }
    }
    Err(invalid())
}

fn string<'a>(input: &mut &'a [u8]) -> Result<&'a str> {
    expect(input, 1)?;
    let size = varint(input)? as usize;
    let (text, rest) = input.split_at_checked(size).ok_or_else(invalid)?;
    *input = rest;
    std::str::from_utf8(text).map_err(|_| invalid())
}

pub fn request(mut input: &[u8]) -> Result<(u32, &str, &str)> {
    for tag in [4, 4, 6, 100, 6] {
        expect(&mut input, tag)?;
    }
    let id = varint(&mut input)?;
    let channel = string(&mut input)?;
    let method = string(&mut input)?;
    Ok((id, channel, method))
}

fn write_varint(output: &mut Vec<u8>, mut value: u32) {
    while value >= 128 {
        output.push(((value & 127) as u8) | 128);
        value >>= 7;
    }
    output.push(value as u8);
}

pub fn response(id: u32, body: Option<&serde_json::Value>) -> Result<Vec<u8>> {
    let mut output = vec![4, 2, 6, 201, 1, 6];
    write_varint(&mut output, id);
    if let Some(body) = body {
        let json = serde_json::to_vec(body)?;
        output.push(5);
        write_varint(
            &mut output,
            u32::try_from(json.len()).map_err(Error::other)?,
        );
        output.extend(json);
    } else {
        output.push(0);
    }
    Ok(output)
}

pub async fn serve<S, F>(
    mut socket: tokio_tungstenite::WebSocketStream<S>,
    route: F,
) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: Fn(&str, &str) -> Result<Option<serde_json::Value>>,
{
    use crate::eh_frame::{self, Frame, HEADER_LEN, MAX_PAYLOAD};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let wire = |kind, id, ack, payload: &[u8]| {
        eh_frame::encode(Frame {
            kind,
            id,
            ack,
            payload,
        })
        .map(|v| Message::Binary(v.into()))
    };
    socket.send(wire(2, 0, 0, br#"{"type":"ok"}"#)?).await?;
    let init = eh_frame::encode(Frame {
        kind: 1,
        id: 1,
        ack: 0,
        payload: &[4, 1, 6, 200, 1],
    })?;
    socket.send(Message::Binary(init.clone().into())).await?;
    let mut outbox = std::collections::VecDeque::from([(1u32, init)]);
    let mut next_id = 2u32;
    let mut ack = 0u32;
    let mut pending = Vec::new();
    let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(5));
    keepalive.tick().await;
    loop {
        tokio::select! {
            _ = keepalive.tick() => socket.send(wire(9, 0, ack, &[])?).await?,
            message = socket.next() => {
                match message.transpose()? {
                    Some(Message::Binary(data)) => {
                        if pending.len() + data.len() > MAX_PAYLOAD + HEADER_LEN { return Err(invalid().into()); }
                        pending.extend_from_slice(&data);
                    }
                    Some(Message::Close(_)) | None => return Ok(()),
                    Some(Message::Ping(_)) => {socket.flush().await?; continue;}
                    Some(Message::Pong(_)) => continue,
                    _ => return Err(invalid().into()),
                }
                let mut consumed = 0;
                while let Some((frame, rest)) = eh_frame::decode(&pending[consumed..])? {
                    let used = HEADER_LEN + frame.payload.len();
                    while outbox.front().is_some_and(|(id, _)| *id <= frame.ack) { outbox.pop_front(); }
                    match frame.kind {
                        1 => {
                            if frame.id > ack + 1 { return Err(invalid().into()); }
                            socket.send(wire(3, 0, ack.max(frame.id), &[])?).await?;
                            if frame.id > ack {
                                ack = frame.id;
                                // Event subscriptions and disposals have no synchronous reply.
                                let subscription = frame.payload.get(..4).is_some_and(|v| v == [4,4,6,102] || v == [4,2,6,103]);
                                if !frame.payload.is_empty() && !subscription {
                                    let (id, channel, method) = request(frame.payload)?;
                                    let body = route(channel, method)?;
                                    let response = response(id, body.as_ref())?;
                                    if outbox.len() >= 256 { return Err(Error::other("management reply backlog exceeded").into()); }
                                    let bytes = eh_frame::encode(Frame {kind:1, id:next_id, ack, payload:&response})?;
                                    socket.send(Message::Binary(bytes.clone().into())).await?;
                                    outbox.push_back((next_id, bytes));
                                    next_id = next_id.checked_add(1).ok_or_else(invalid)?;
                                }
                            }
                        }
                        6 => for (_, bytes) in &outbox { socket.send(Message::Binary(bytes.clone().into())).await?; },
                        5 => return Ok(()),
                        3 | 9 => (),
                        _ => return Err(invalid().into()),
                    }
                    consumed += used;
                    if rest.is_empty() {break;}
                }
                pending.drain(..consumed);
            }
        }
    }
}
