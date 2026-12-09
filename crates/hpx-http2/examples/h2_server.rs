//! Minimal HTTP/2 server used by the manual h2spec CI job.
//!
//! It answers every request with `200 OK` and a small body. Protocol-level
//! behaviour (SETTINGS, PING, GOAWAY, flow control) comes from the vendored
//! `http2` server implementation, so h2spec exercises the library rather than
//! an application framework.

use std::time::Duration;

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:8080").await?;
    loop {
        let (socket, _) = listener.accept().await?;
        tokio::spawn(async move {
            // Keep a duplicate handle so a failed handshake can be closed
            // cleanly: dropping the handshake-owned stream with unread client
            // bytes queued makes the kernel send RST instead of FIN.
            let std_socket = match socket.into_std() {
                Ok(socket) => socket,
                Err(_) => return,
            };
            let drain = match std_socket.try_clone() {
                Ok(drain) => drain,
                Err(_) => return,
            };
            let socket = match TcpStream::from_std(std_socket) {
                Ok(socket) => socket,
                Err(_) => return,
            };
            let mut drain = match TcpStream::from_std(drain) {
                Ok(drain) => drain,
                Err(_) => return,
            };
            let mut connection = match http2::server::handshake(socket).await {
                Ok(connection) => {
                    drop(drain);
                    connection
                }
                Err(_) => {
                    close_gracefully(&mut drain).await;
                    return;
                }
            };
            while let Some(accepted) = connection.accept().await {
                let Ok((request, mut respond)) = accepted else {
                    break;
                };
                // Handle each request on its own task. The `Connection`
                // future must keep being polled for body frames to arrive and
                // for queued response frames to be flushed; awaiting the body
                // inline would deadlock a client that sends headers and data
                // in separate writes.
                tokio::spawn(async move {
                    let mut body = request.into_body();
                    while let Some(Ok(_)) = body.data().await {}
                    let _ = body.trailers().await;

                    let response = http::Response::builder()
                        .status(http::StatusCode::OK)
                        .header(http::header::CONTENT_LENGTH, "5")
                        .body(())
                        .expect("static response");
                    let Ok(mut send) = respond.send_response(response, false) else {
                        return;
                    };
                    let _ = send.send_data(bytes::Bytes::from_static(b"hello"), true);
                });
            }
        });
    }
}

/// Half-close and drain a rejected connection so the peer observes FIN.
async fn close_gracefully(socket: &mut TcpStream) {
    let _ = socket.shutdown().await;
    let mut buf = [0u8; 1024];
    loop {
        match tokio::time::timeout(Duration::from_millis(250), socket.read(&mut buf)).await {
            Ok(Ok(0) | Err(_)) | Err(_) => break,
            Ok(Ok(_)) => {}
        }
    }
}
