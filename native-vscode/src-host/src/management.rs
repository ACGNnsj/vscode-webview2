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

#[derive(Clone, Debug, PartialEq)]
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

#[derive(Clone, Debug)]
pub struct Event {
    pub channel: String,
    pub name: String,
    pub destination: Option<u32>,
    /// The Workbench window session this event belongs to, when it has one.
    pub session: Option<String>,
    pub body: Value,
}

/// Whether one event belongs to one subscription: the channel and name match,
/// an explicit destination must be this subscription, and a session-tagged
/// event only reaches subscriptions registered with that session.
fn delivers(
    event: &Event,
    id: u32,
    channel: &str,
    name: &str,
    destination: Option<u32>,
    session: Option<&str>,
) -> bool {
    channel == event.channel
        && name == event.name
        && destination.is_none_or(|only| only == id)
        && event
            .session
            .as_deref()
            .is_none_or(|only| session == Some(only))
}

enum Incoming {
    Call(u32, Result<(String, String, Value)>),
    Listen(u32, Result<(String, String, Value)>),
    Dispose(u32),
    Cancel(u32),
    Notification,
}

fn incoming(mut input: &[u8], first: bool) -> Result<Incoming> {
    let original = input;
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
        return Ok(Incoming::Notification);
    }
    expect(&mut input, 4)?;
    let size = varint(&mut input)?;
    expect(&mut input, 6)?;
    let kind = varint(&mut input)?;
    if matches!((kind, size), (100 | 102, 4)) {
        expect(&mut input, 6)?;
        let id = varint(&mut input)?;
        if kind == 100 {
            return Ok(Incoming::Call(
                id,
                request(original).map(|(_, channel, method, args)| {
                    (channel.to_owned(), method.to_owned(), args)
                }),
            ));
        }
        let subscription = (|| {
            let channel = string(&mut input)?.to_owned();
            let name = string(&mut input)?.to_owned();
            // The four-item header is followed by the serialized event arguments.
            let params = value(&mut input, 0, &mut 65536)?;
            if !input.is_empty() {
                return Err(invalid());
            }
            Ok((channel, name, params))
        })();
        return Ok(Incoming::Listen(id, subscription));
    }
    let notification = match (kind, size) {
        (200, 1) => Incoming::Notification,
        (101 | 103, 2) => {
            expect(&mut input, 6)?;
            let id = varint(&mut input)?;
            if kind == 103 {
                Incoming::Dispose(id)
            } else {
                Incoming::Cancel(id)
            }
        }
        _ => return Err(invalid()),
    };
    // Older peers omit the undefined body on notifications.
    if !input.is_empty() {
        expect(&mut input, 0)?;
    }
    if !input.is_empty() {
        return Err(invalid());
    }
    Ok(notification)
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

fn error_response(id: u32, error: Error) -> Result<Vec<u8>> {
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
    reply(
        id,
        202,
        Some(&Value::Json(serde_json::json!({
            "name":name, "message":error.to_string(), "stack":[]
        }))),
    )
}

fn enqueue(
    outbox: &mut std::collections::VecDeque<(u32, Vec<u8>)>,
    next_id: &mut u32,
    ack: u32,
    payload: &[u8],
) -> Result<Vec<u8>> {
    if outbox.len() >= 256 {
        return Err(Error::other("management reply backlog exceeded"));
    }
    let following = next_id.checked_add(1).ok_or_else(invalid)?;
    let bytes = crate::eh_frame::encode(crate::eh_frame::Frame {
        kind: 1,
        id: *next_id,
        ack,
        payload,
    })?;
    outbox.push_back((*next_id, bytes.clone()));
    *next_id = following;
    Ok(bytes)
}

pub async fn serve<S, F>(
    socket: tokio_tungstenite::WebSocketStream<S>,
    route: F,
) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: Fn(&str, &str, &Value) -> Result<Option<Value>> + Send + Sync + 'static,
{
    let (_, events) = tokio::sync::broadcast::channel(1);
    serve_with_events(socket, route, events).await
}

pub async fn serve_with_events<S, F>(
    socket: tokio_tungstenite::WebSocketStream<S>,
    route: F,
    events: tokio::sync::broadcast::Receiver<Event>,
) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: Fn(&str, &str, &Value) -> Result<Option<Value>> + Send + Sync + 'static,
{
    serve_with_forward(socket, route, events, None).await
}

// A paste can produce many input calls before the PTY acknowledges any of them.
pub const TERMINAL_QUEUE: usize = 256;
// The Workbench fans out file probes (workspace scan, config discovery, MCP
// manifest) in bursts well past 32; a low budget turned those into errors.
const CALL_BUDGET: usize = 256;
const TERMINAL_REQUEST_MAX: usize = 256 * 1024;

pub struct Forward {
    pub input: tokio::sync::mpsc::Sender<Vec<u8>>,
    pub output: tokio::sync::mpsc::Receiver<Result<Vec<u8>>>,
    pub _workers: tokio::task::JoinSet<()>,
}

impl Forward {
    fn send(&self, payload: &[u8]) -> Result<()> {
        if payload.len() > TERMINAL_REQUEST_MAX {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "terminal request too large",
            ));
        }
        self.input
            .try_send(payload.to_vec())
            .map_err(|_| Error::other("terminal request queue unavailable"))
    }
}

pub async fn serve_with_forward<S, F>(
    socket: tokio_tungstenite::WebSocketStream<S>,
    route: F,
    events: tokio::sync::broadcast::Receiver<Event>,
    forward: Option<Forward>,
) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: Fn(&str, &str, &Value) -> Result<Option<Value>> + Send + Sync + 'static,
{
    serve_impl(
        socket,
        route,
        |_channel, _name, _args, _id| Ok(None),
        events,
        forward,
    )
    .await
}

pub async fn serve_with_forward_listen<S, F, G>(
    socket: tokio_tungstenite::WebSocketStream<S>,
    route: F,
    listen: G,
    events: tokio::sync::broadcast::Receiver<Event>,
    forward: Option<Forward>,
) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: Fn(&str, &str, &Value) -> Result<Option<Value>> + Send + Sync + 'static,
    G: Fn(&str, &str, &Value, u32) -> Result<Option<Value>> + Send + Sync + 'static,
{
    serve_impl(socket, route, listen, events, forward).await
}

async fn serve_impl<S, F, G>(
    mut socket: tokio_tungstenite::WebSocketStream<S>,
    route: F,
    listen: G,
    mut events: tokio::sync::broadcast::Receiver<Event>,
    mut forward: Option<Forward>,
) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: Fn(&str, &str, &Value) -> Result<Option<Value>> + Send + Sync + 'static,
    G: Fn(&str, &str, &Value, u32) -> Result<Option<Value>> + Send + Sync + 'static,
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
    let mut calls: tokio::task::JoinSet<(u32, Result<Option<Value>>)> = tokio::task::JoinSet::new();
    let mut subscriptions: std::collections::HashMap<
        u32,
        (String, String, Option<u32>, Option<String>),
    > = std::collections::HashMap::new();
    let mut forwarded_calls = std::collections::HashSet::new();
    let mut forwarded_events = std::collections::HashSet::new();
    let mut events_open = true;
    let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(5));
    keepalive.tick().await;
    loop {
        tokio::select! {
            _ = keepalive.tick() => socket.send(wire(9, 0, ack, &[])?).await?,
            packet = async { forward.as_mut().expect("forward enabled").output.recv().await }, if forward.is_some() => {
                let payload = packet.ok_or_else(|| Error::other("terminal helper stopped"))??;
                let mut header = payload.as_slice();
                expect(&mut header, 4)?;
                let size = varint(&mut header)?;
                expect(&mut header, 6)?;
                let kind = varint(&mut header)?;
                if kind == 200 && size == 1 { continue; }
                if size != 2 { return Err(invalid().into()); }
                expect(&mut header, 6)?;
                let id = varint(&mut header)?;
                match kind {
                    201..=203 if forwarded_calls.remove(&id) => (),
                    204 if forwarded_events.contains(&id) => (),
                    // The helper may already have written an event when the client unsubscribes.
                    204 => continue,
                    _ => return Err(invalid().into()),
                }
                socket.send(Message::Binary(enqueue(&mut outbox, &mut next_id, ack, &payload)?.into())).await?;
            }
            completed = calls.join_next(), if !calls.is_empty() => {
                let (id, result) = completed.ok_or_else(invalid)??;
                let payload = match result {
                    Ok(body) => response(id, body.as_ref()).or_else(|error| error_response(id, error))?,
                    Err(error) => error_response(id, error)?,
                };
                socket.send(Message::Binary(enqueue(&mut outbox, &mut next_id, ack, &payload)?.into())).await?;
            }
            event = events.recv(), if events_open => {
                match event {
                    Ok(event) => {
                        for (&id, (channel, name, destination, session)) in &subscriptions {
                            if delivers(&event, id, channel, name, *destination, session.as_deref()) {
                                let payload = reply(id, 204, Some(&event.body))
                                    .or_else(|error| error_response(id, error))?;
                                socket.send(Message::Binary(enqueue(&mut outbox, &mut next_id, ack, &payload)?.into())).await?;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => events_open = false,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        for &id in subscriptions.keys() {
                            let payload = error_response(id, Error::other("management event receiver lagged"))?;
                            socket.send(Message::Binary(enqueue(&mut outbox, &mut next_id, ack, &payload)?.into())).await?;
                        }
                        subscriptions.clear();
                    }
                }
            }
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
                            if frame.id > ack.checked_add(1).ok_or_else(invalid)? { return Err(invalid().into()); }
                            socket.send(wire(3, 0, ack.max(frame.id), &[])?).await?;
                            if frame.id > ack {
                                ack = frame.id;
                                let failure = match incoming(frame.payload, frame.id == 1)? {
                                    Incoming::Call(id, Ok((channel, _, _))) if channel == "remoteterminal" && forward.is_some() => {
                                        if forwarded_calls.len() >= TERMINAL_QUEUE || forwarded_calls.contains(&id) || forwarded_events.contains(&id) {
                                            Some((id, Error::other("terminal RPC concurrency limit exceeded")))
                                        } else {
                                            match forward.as_ref().expect("forward enabled").send(frame.payload) {
                                                Ok(()) => { forwarded_calls.insert(id); None }
                                                Err(error) => Some((id, error)),
                                            }
                                        }
                                    }
                                    Incoming::Listen(id, Ok((channel, _, _))) if channel == "remoteterminal" && forward.is_some() => {
                                        if forwarded_events.len() >= TERMINAL_QUEUE || forwarded_events.contains(&id) || forwarded_calls.contains(&id) {
                                            Some((id, Error::other("terminal subscription limit exceeded")))
                                        } else {
                                            match forward.as_ref().expect("forward enabled").send(frame.payload) {
                                                Ok(()) => { forwarded_events.insert(id); None }
                                                Err(error) => Some((id, error)),
                                            }
                                        }
                                    }
                                    Incoming::Call(id, Ok((channel, method, args))) if calls.len() < CALL_BUDGET => {
                                        let route = route.clone();
                                        // ponytail: a fixed blocking-call budget per connection; running routes require cooperative cancellation.
                                        calls.spawn_blocking(move || (id, route(&channel, &method, &args)));
                                        None
                                    }
                                    Incoming::Call(id, Ok(_)) => Some((id, Error::other("management RPC concurrency limit exceeded"))),
                                    Incoming::Call(id, Err(error)) | Incoming::Listen(id, Err(error)) => Some((id, error)),
                                    Incoming::Listen(id, Ok((channel, name, params))) => {
                                        // The Workbench tags its fileChange subscription with
                                        // the window session; remember it so file events stay
                                        // inside the window that watched them.
                                        let session = if channel == "remoteFilesystem" && name == "fileChange" {
                                            params.json().ok().and_then(|value| {
                                                value.get(0).and_then(serde_json::Value::as_str).map(str::to_owned)
                                            })
                                        } else {
                                            None
                                        };
                                        if subscriptions.len() >= 256 && !subscriptions.contains_key(&id) {
                                            Some((id, Error::other("management subscription limit exceeded")))
                                        } else {
                                            match listen(&channel, &name, &params, id) {
                                                Ok(Some(_)) => {
                                                    subscriptions.insert(id, (channel, name, Some(id), session));
                                                    None
                                                }
                                                Ok(None) => {
                                                    subscriptions.insert(id, (channel, name, None, session));
                                                    None
                                                }
                                                Err(error) => Some((id, error)),
                                            }
                                        }
                                    }
                                    Incoming::Dispose(id) => {
                                        if forwarded_events.remove(&id) { forward.as_ref().expect("forward enabled").send(frame.payload)?; }
                                        subscriptions.remove(&id); None
                                    }
                                    Incoming::Cancel(id) => {
                                        if forwarded_calls.contains(&id) { forward.as_ref().expect("forward enabled").send(frame.payload)?; }
                                        None
                                    }
                                    Incoming::Notification => None,
                                };
                                if let Some((id, error)) = failure {
                                    let payload = error_response(id, error)?;
                                    socket.send(Message::Binary(enqueue(&mut outbox, &mut next_id, ack, &payload)?.into())).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_event_reaches_only_its_own_subscription() {
        let event = Event {
            channel: "remoteFilesystem".into(),
            name: "fileChange".into(),
            destination: None,
            session: Some("window-a".into()),
            body: serde_json::json!([]).into(),
        };
        assert!(delivers(
            &event,
            7,
            "remoteFilesystem",
            "fileChange",
            None,
            Some("window-a")
        ));
        assert!(!delivers(
            &event,
            7,
            "remoteFilesystem",
            "fileChange",
            None,
            Some("window-b")
        ));
        assert!(!delivers(
            &event,
            7,
            "remoteFilesystem",
            "fileChange",
            None,
            None
        ));
        // Untagged events keep the old broadcast behaviour.
        let untagged = Event {
            session: None,
            ..event
        };
        assert!(delivers(
            &untagged,
            7,
            "remoteFilesystem",
            "fileChange",
            None,
            None
        ));
    }
}
