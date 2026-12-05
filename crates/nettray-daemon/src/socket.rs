// SPDX-License-Identifier: MIT
use std::future::Future;
use std::os::unix::io::FromRawFd;
use std::sync::Arc;

use nettray_core::framing::IpcFramed;
use nettray_core::ipc::{DEFAULT_SOCKET_PATH, ErrorCode, Event, IPC_VERSION, Request, Response};
use nettray_core::state::{STATE_CHANGED_EVENT, StateSnapshot};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;

use crate::DaemonError;
use crate::state::{SharedDaemonState, dispatch};

pub(crate) fn get_listener() -> Result<UnixListener, DaemonError> {
    // Socket activation: systemd passed us a pre-bound fd.
    if std::env::var("LISTEN_FDS").is_ok_and(|v| v.parse::<i32>().unwrap_or(0) >= 1) {
        let fd = 3;
        // SAFETY: with LISTEN_FDS >= 1, fd 3 is a socket owned by this process.
        let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(fd) };
        listener.set_nonblocking(true)?;
        return Ok(UnixListener::from_std(listener)?);
    }

    let path = std::env::var("NETTRAY_SOCK").unwrap_or_else(|_| DEFAULT_SOCKET_PATH.to_string());

    if let Some(dir) = std::path::Path::new(&path).parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir)?;
    }

    if std::fs::symlink_metadata(&path).is_ok() {
        std::fs::remove_file(&path)?;
    }

    let listener = UnixListener::bind(&path)?;
    let mut permissions = std::fs::metadata(&path)?.permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o660);
    std::fs::set_permissions(&path, permissions)?;
    Ok(listener)
}

pub(crate) async fn serve_connection(
    socket: UnixStream,
    state: SharedDaemonState,
) -> Result<(), DaemonError> {
    let subscription = Some(state.lock().await.subscribe());
    handle_connection(
        socket,
        move |request| dispatch(Arc::clone(&state), request),
        subscription,
    )
    .await
}

async fn handle_connection<S, F, Fut>(
    socket: S,
    handler: F,
    mut subscription: Option<watch::Receiver<StateSnapshot>>,
) -> Result<(), DaemonError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Fn(Request) -> Fut,
    Fut: Future<Output = Response>,
{
    let mut transport = IpcFramed::new(socket);

    loop {
        let frame = match transport.read_frame().await {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                // A codec decoding error poisons `Framed`, so report fatal
                // framing errors directly on the underlying stream and close.
                let response = Response::error(
                    "unknown".to_string(),
                    ErrorCode::InvalidParams,
                    error.to_string(),
                );
                let mut frame = serde_json::to_vec(&response)?;
                frame.push(b'\n');
                let mut socket = transport.into_inner();
                socket.write_all(&frame).await?;
                socket.shutdown().await?;
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };

        let response = match serde_json::from_str::<Request>(&frame) {
            Ok(request) if request.v != IPC_VERSION => Response::error(
                request.id,
                ErrorCode::VersionMismatch,
                format!("Unsupported version: {}, expected {IPC_VERSION}", request.v),
            ),
            Ok(request) => {
                if request.method == "state.subscribe"
                    && let Some(receiver) = subscription.take()
                {
                    let response =
                        Response::success(request.id, serde_json::json!({"result": "subscribed"}));
                    write_response(&mut transport, &response).await?;
                    stream_state_events(&mut transport, receiver).await?;
                    return Ok(());
                }

                handler(request).await
            }
            Err(error) => Response::error(
                "unknown".to_string(),
                ErrorCode::InvalidParams,
                format!("Invalid JSON request: {error}"),
            ),
        };

        write_response(&mut transport, &response).await?;
    }

    Ok(())
}

async fn stream_state_events<T>(
    transport: &mut IpcFramed<T>,
    mut receiver: watch::Receiver<StateSnapshot>,
) -> Result<(), DaemonError>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    let initial = receiver.borrow_and_update().clone();
    write_state_event(transport, &initial).await?;

    while receiver.changed().await.is_ok() {
        let snapshot = receiver.borrow_and_update().clone();
        write_state_event(transport, &snapshot).await?;
    }

    Ok(())
}

async fn write_state_event<T>(
    transport: &mut IpcFramed<T>,
    snapshot: &StateSnapshot,
) -> Result<(), DaemonError>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    let event = Event::new(STATE_CHANGED_EVENT, serde_json::to_value(snapshot)?);
    let frame = serde_json::to_string(&event)?;
    transport.write_frame(&frame).await?;
    Ok(())
}

async fn write_response<T>(
    transport: &mut IpcFramed<T>,
    response: &Response,
) -> Result<(), DaemonError>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    let frame = serde_json::to_string(response)?;
    transport.write_frame(&frame).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nettray_core::framing::MAX_FRAME_SIZE;
    use nettray_core::types::NettrayState;
    use serde_json::json;
    use tokio::io::AsyncReadExt;
    use tokio::task::JoinHandle;

    fn test_connection() -> (UnixStream, JoinHandle<Result<(), DaemonError>>) {
        let (client, server) = UnixStream::pair().expect("create Unix socket pair");
        let server = tokio::spawn(handle_connection(
            server,
            |request| async move { Response::success(request.id, json!({ "method": request.method })) },
            None,
        ));
        (client, server)
    }

    fn request_frame(method: &str) -> (String, String) {
        let request = Request::new(method, serde_json::Value::Null);
        let id = request.id.clone();
        let mut frame = serde_json::to_string(&request).expect("serialize request");
        frame.push('\n');
        (id, frame)
    }

    async fn read_response(client: &mut UnixStream) -> Response {
        let mut frame = Vec::new();
        loop {
            let byte = client.read_u8().await.expect("read response frame");
            if byte == b'\n' {
                break;
            }
            frame.push(byte);
        }
        serde_json::from_slice(&frame).expect("parse response")
    }

    async fn read_event(client: &mut UnixStream) -> Event {
        let mut frame = Vec::new();
        loop {
            let byte = client.read_u8().await.expect("read event frame");
            if byte == b'\n' {
                break;
            }
            frame.push(byte);
        }
        serde_json::from_slice(&frame).expect("parse event")
    }

    #[tokio::test]
    async fn handles_a_request_fragmented_across_reads() {
        let (mut client, server) = test_connection();
        let (id, frame) = request_frame("daemon.status");

        for chunk in frame.as_bytes().chunks(3) {
            client.write_all(chunk).await.expect("write request chunk");
            tokio::task::yield_now().await;
        }

        let response = read_response(&mut client).await;
        assert_eq!(response.id, id);
        assert_eq!(response.result, Some(json!({ "method": "daemon.status" })));

        drop(client);
        server
            .await
            .expect("join server")
            .expect("serve connection");
    }

    #[tokio::test]
    async fn handles_multiple_coalesced_requests_on_one_connection() {
        let (mut client, server) = test_connection();
        let (first_id, first) = request_frame("first");
        let (second_id, second) = request_frame("second");

        client
            .write_all(format!("{first}{second}").as_bytes())
            .await
            .expect("write coalesced requests");

        assert_eq!(read_response(&mut client).await.id, first_id);
        assert_eq!(read_response(&mut client).await.id, second_id);

        drop(client);
        server
            .await
            .expect("join server")
            .expect("serve connection");
    }

    #[tokio::test]
    async fn rejects_malformed_json_and_continues() {
        let (mut client, server) = test_connection();
        let (id, request) = request_frame("daemon.status");

        client
            .write_all(format!("not-json\n{request}").as_bytes())
            .await
            .expect("write malformed and valid requests");

        let error = read_response(&mut client).await;
        assert_eq!(error.id, "unknown");
        assert_eq!(
            error.error.expect("error response").code,
            ErrorCode::InvalidParams
        );

        let success = read_response(&mut client).await;
        assert_eq!(success.id, id);
        assert!(success.error.is_none());

        drop(client);
        server
            .await
            .expect("join server")
            .expect("serve connection");
    }

    #[tokio::test]
    async fn rejects_an_oversized_frame_and_closes_the_connection() {
        let (mut client, server) = test_connection();
        let oversized = format!("{}\n", "x".repeat(MAX_FRAME_SIZE + 1));

        client
            .write_all(oversized.as_bytes())
            .await
            .expect("write oversized request");

        let error = read_response(&mut client).await;
        assert_eq!(
            error.error.expect("error response").code,
            ErrorCode::InvalidParams
        );
        let error = client.read_u8().await.expect_err("connection should close");
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);

        server
            .await
            .expect("join server")
            .expect("serve connection");
    }

    #[tokio::test]
    async fn rejects_a_version_mismatch_and_continues() {
        let (mut client, server) = test_connection();
        let mut request = Request::new("daemon.status", serde_json::Value::Null);
        request.v = IPC_VERSION + 1;
        let id = request.id.clone();
        let mut frame = serde_json::to_string(&request).expect("serialize request");
        frame.push('\n');

        client
            .write_all(frame.as_bytes())
            .await
            .expect("write mismatched request");

        let error = read_response(&mut client).await;
        assert_eq!(error.id, id);
        assert_eq!(error.v, IPC_VERSION);
        assert_eq!(
            error.error.expect("error response").code,
            ErrorCode::VersionMismatch
        );

        let (valid_id, valid_request) = request_frame("daemon.status");
        client
            .write_all(valid_request.as_bytes())
            .await
            .expect("write valid request after version mismatch");
        assert_eq!(read_response(&mut client).await.id, valid_id);

        drop(client);
        server
            .await
            .expect("join server")
            .expect("serve connection");
    }

    #[tokio::test]
    async fn subscribes_and_streams_the_initial_then_changed_state() {
        let (mut client, server) = UnixStream::pair().expect("create Unix socket pair");
        let initial = StateSnapshot {
            revision: 1,
            state: NettrayState::default(),
        };
        let changed = StateSnapshot {
            revision: 2,
            state: NettrayState::default(),
        };
        let (sender, receiver) = watch::channel(initial.clone());

        let server = tokio::spawn(async move {
            let mut transport = IpcFramed::new(server);
            stream_state_events(&mut transport, receiver).await
        });

        let event = read_event(&mut client).await;
        assert_eq!(event.event, STATE_CHANGED_EVENT);
        assert_eq!(
            event.data,
            serde_json::to_value(&initial).expect("serialize initial snapshot")
        );

        sender.send_replace(changed.clone());
        let event = read_event(&mut client).await;
        assert_eq!(event.event, STATE_CHANGED_EVENT);
        assert_eq!(
            event.data,
            serde_json::to_value(&changed).expect("serialize changed snapshot")
        );

        drop(sender);
        drop(client);
        server.await.expect("join server").expect("stream events");
    }

    #[tokio::test]
    async fn state_subscribe_returns_then_streams_snapshots() {
        let (mut client, server) = UnixStream::pair().expect("create Unix socket pair");
        let initial = StateSnapshot {
            revision: 1,
            state: NettrayState::default(),
        };
        let changed = StateSnapshot {
            revision: 2,
            state: NettrayState::default(),
        };
        let (sender, receiver) = watch::channel(initial.clone());

        let server = tokio::spawn(handle_connection(
            server,
            |_request| async move { panic!("state.subscribe should bypass the request handler") },
            Some(receiver),
        ));

        let (id, request) = request_frame("state.subscribe");
        client
            .write_all(request.as_bytes())
            .await
            .expect("write subscribe request");

        let response = read_response(&mut client).await;
        assert_eq!(response.id, id);
        assert_eq!(response.result, Some(json!({"result": "subscribed"})));

        let initial_event = read_event(&mut client).await;
        assert_eq!(initial_event.event, STATE_CHANGED_EVENT);
        assert_eq!(
            initial_event.data,
            serde_json::to_value(&initial).expect("serialize initial snapshot")
        );

        sender.send_replace(changed.clone());
        let event = read_event(&mut client).await;
        assert_eq!(event.event, STATE_CHANGED_EVENT);
        assert_eq!(
            event.data,
            serde_json::to_value(&changed).expect("serialize changed snapshot")
        );

        drop(sender);
        drop(client);
        server
            .await
            .expect("join server")
            .expect("serve connection");
    }
}
