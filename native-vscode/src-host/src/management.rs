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

#[derive(Debug, PartialEq)]
pub enum Value {
    Json(serde_json::Value),
    Buffer(Vec<u8>),
    Array(Vec<Value>),
    Undefined,
}

impl From<serde_json::Value> for Value {
    fn from(value: serde_json::Value) -> Self {
        Self::Json(value)
    }
}

impl Value {
    pub fn json(&self) -> Result<&serde_json::Value> {
        match self {
            Self::Json(value) => Ok(value),
            _ => Err(invalid()),
        }
    }
}

fn value(input: &mut &[u8], depth: usize, remaining: &mut usize) -> Result<Value> {
    if depth > 32 || *remaining == 0 {
        return Err(invalid());
    }
    *remaining -= 1;
    let tag = byte(input)?;
    if tag == 0 {
        return Ok(Value::Undefined);
    }
    let size = varint(input)? as usize;
    if tag == 6 {
        return Ok(Value::Json(serde_json::json!(size)));
    }
    if tag == 4 {
        if size > input.len() || size > *remaining {
            return Err(invalid());
        }
        return (0..size)
            .map(|_| value(input, depth + 1, remaining))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array);
    }
    let (data, rest) = input.split_at_checked(size).ok_or_else(invalid)?;
    *input = rest;
    match tag {
        1 => Ok(Value::Json(serde_json::json!(
            std::str::from_utf8(data).map_err(|_| invalid())?
        ))),
        2 | 3 => Ok(Value::Buffer(data.to_vec())),
        5 => Ok(Value::Json(serde_json::from_slice(data)?)),
        _ => Err(invalid()),
    }
}

pub fn request(mut input: &[u8]) -> Result<(u32, &str, &str, Value)> {
    if input.len() > crate::eh_frame::MAX_PAYLOAD {
        return Err(invalid());
    }
    for tag in [4, 4, 6, 100, 6] {
        expect(&mut input, tag)?;
    }
    let id = varint(&mut input)?;
    let channel = string(&mut input)?;
    let method = string(&mut input)?;
    let args = value(&mut input, 0, &mut 65536)?;
    if !input.is_empty() {
        return Err(invalid());
    }
    Ok((id, channel, method, args))
}

fn notification(mut input: &[u8], first: bool) -> Result<bool> {
    if input.first() == Some(&5) && first {
        byte(&mut input)?;
        let size = varint(&mut input)? as usize;
        if input.len() != size {
            return Err(invalid());
        }
        let context: serde_json::Value = serde_json::from_slice(input)?;
        if !context["remoteAuthority"].is_string() || !context["clientId"].is_string() {
            return Err(invalid());
        }
        return Ok(true);
    }
    expect(&mut input, 4)?;
    let size = varint(&mut input)?;
    expect(&mut input, 6)?;
    match (varint(&mut input)?, size) {
        (100, 4) => return Ok(false),
        (200, 1) => (),
        (101 | 103, 2) => {
            expect(&mut input, 6)?;
            varint(&mut input)?;
        }
        (102, 4) => {
            expect(&mut input, 6)?;
            varint(&mut input)?;
            string(&mut input)?;
            string(&mut input)?;
        }
        _ => return Err(invalid()),
    }
    Ok(true)
}

fn write_varint(output: &mut Vec<u8>, mut value: u32) {
    while value >= 128 {
        output.push(((value & 127) as u8) | 128);
        value >>= 7;
    }
    output.push(value as u8);
}

pub fn response(id: u32, body: Option<&Value>) -> Result<Vec<u8>> {
    reply(id, 201, body)
}

fn reply(id: u32, kind: u8, body: Option<&Value>) -> Result<Vec<u8>> {
    let mut output = vec![4, 2, 6, kind, 1, 6];
    write_varint(&mut output, id);
    if let Some(Value::Buffer(bytes)) = body {
        if bytes.len() > crate::eh_frame::MAX_PAYLOAD - 32 {
            return Err(invalid());
        }
        output.push(3);
        write_varint(
            &mut output,
            u32::try_from(bytes.len()).map_err(Error::other)?,
        );
        output.extend_from_slice(bytes);
    } else if let Some(Value::Json(body)) = body {
        let json = serde_json::to_vec(body)?;
        output.push(5);
        write_varint(
            &mut output,
            u32::try_from(json.len()).map_err(Error::other)?,
        );
        output.extend(json);
    } else if matches!(body, None | Some(Value::Undefined)) {
        output.push(0);
    } else {
        return Err(invalid());
    }
    Ok(output)
}

pub async fn serve<S, F>(
    mut socket: tokio_tungstenite::WebSocketStream<S>,
    route: F,
) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: Fn(&str, &str, &Value) -> Result<Option<Value>> + Send + Sync + 'static,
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
    let route = std::sync::Arc::new(route);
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
                                if !notification(frame.payload, frame.id == 1)? {
                                    // A malformed body still has a request id: reject this RPC, not the connection.
                                    let mut header = frame.payload;
                                    for tag in [4, 4, 6, 100, 6] { expect(&mut header, tag)?; }
                                    let id = varint(&mut header)?;
                                    let result = match request(frame.payload) {
                                        Ok((_, channel, method, args)) => {
                                            let route = route.clone();
                                            let channel = channel.to_owned();
                                            let method = method.to_owned();
                                            tokio::task::spawn_blocking(move || route(&channel, &method, &args)).await?
                                        }
                                        Err(error) => Err(error),
                                    };
                                    let response = match result {
                                        Ok(body) => response(id, body.as_ref())?,
                                        Err(error) => {
                                            let name = match error.kind() {
                                                ErrorKind::NotFound => "EntryNotFound (FileSystemError)",
                                                ErrorKind::AlreadyExists => "EntryExists (FileSystemError)",
                                                ErrorKind::PermissionDenied => "NoPermissions (FileSystemError)",
                                                ErrorKind::IsADirectory => "EntryIsADirectory (FileSystemError)",
                                                ErrorKind::NotADirectory => "EntryNotADirectory (FileSystemError)",
                                                ErrorKind::FileTooLarge => "EntryTooLarge (FileSystemError)",
                                                ErrorKind::Unsupported => "Unsupported",
                                                _ => "Error",
                                            };
                                            reply(id, 202, Some(&Value::Json(serde_json::json!({
                                                "name":name, "message":error.to_string(), "stack":[]
                                            }))))?
                                        }
                                    };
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
