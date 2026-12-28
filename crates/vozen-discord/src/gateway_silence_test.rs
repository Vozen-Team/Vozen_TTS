//! Discord drops the connection and accepts the next one without ever answering it. Serenity waits
//! for that answer without a limit, and meanwhile its last known stage stays Connected.

use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serenity::{
    client::ClientBuilder, gateway::ConnectionStage, http::HttpBuilder,
    model::gateway::GatewayIntents,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_tungstenite::{accept_async, tungstenite::Message};

use crate::{GatewayState, VozenGatewayHandler, gateway_watch, run_gateway_watch, shard_reports};

const TALKS_FOR: Duration = Duration::from_secs(20);

async fn serve_rest(listener: TcpListener, gateway_url: String) {
    let body = serde_json::json!({
        "url": gateway_url,
        "shards": 1,
        "session_start_limit": {
            "total": 1000, "remaining": 1000, "reset_after": 0, "max_concurrency": 1
        }
    })
    .to_string();
    loop {
        let (mut stream, _) = listener.accept().await.expect("REST connection");
        let mut request = [0_u8; 4096];
        let _ = stream.read(&mut request).await;
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(answer.as_bytes()).await;
    }
}

/// One normal session that ends without a word, then connections that nobody answers.
async fn serve_gateway(listener: TcpListener, gateway_url: String) {
    let (stream, _) = listener.accept().await.expect("gateway connection");
    let mut socket = accept_async(stream).await.expect("gateway handshake");
    let hello = serde_json::json!({"op": 10, "d": {"heartbeat_interval": 1000}});
    let ready = serde_json::json!({"op": 0, "s": 1, "t": "READY", "d": {
        "v": 10,
        "user": {
            "id": "1", "username": "bot", "discriminator": "0", "avatar": null,
            "bot": true, "mfa_enabled": false, "verified": true
        },
        "guilds": [],
        "session_id": "session",
        "resume_gateway_url": gateway_url,
        "shard": [0, 1],
        "application": {"id": "1", "flags": 0}
    }});
    let send = |value: &serde_json::Value| Message::Text(value.to_string());
    socket.send(send(&hello)).await.expect("hello");
    let session = async {
        while let Some(Ok(message)) = socket.next().await {
            let Ok(text) = message.into_text() else {
                continue;
            };
            let request: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
            match request["op"].as_u64() {
                Some(1) => {
                    let _ = socket.send(send(&serde_json::json!({"op": 11}))).await;
                }
                Some(2) => socket.send(send(&ready)).await.expect("ready"),
                _ => {}
            }
        }
    };
    let _ = tokio::time::timeout(TALKS_FOR, session).await;
    drop(socket);

    let mut unanswered = Vec::new();
    while let Ok(connection) = listener.accept().await {
        unanswered.push(connection);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "waits for the real two minute limit"]
async fn a_reconnection_that_never_ends_restarts_the_bot() {
    let rest = TcpListener::bind("127.0.0.1:0").await.expect("REST port");
    let gateway = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("gateway port");
    let rest_url = format!("http://{}", rest.local_addr().expect("REST address"));
    let gateway_url = format!("ws://{}", gateway.local_addr().expect("gateway address"));
    tokio::spawn(serve_rest(rest, gateway_url.clone()));
    tokio::spawn(serve_gateway(gateway, gateway_url));

    let state = GatewayState::default();
    let http = HttpBuilder::new("synthetic")
        .proxy(rest_url)
        .ratelimiter_disabled(true)
        .build();
    let mut client = ClientBuilder::new_with_http(http, GatewayIntents::GUILDS)
        .event_handler(VozenGatewayHandler {
            gateway_state: state.clone(),
            event_sink: None,
            presence_text: "test".into(),
        })
        .await
        .expect("client");
    let shards = client.shard_manager.clone();
    let started = Instant::now();
    // Well after the connection died, everything the bot used to look at still says it is fine.
    let misled = tokio::spawn({
        let (state, shards) = (state.clone(), shards.clone());
        async move {
            tokio::time::sleep(TALKS_FOR + Duration::from_secs(80)).await;
            let stages: Vec<_> = shard_reports(&shards)
                .await
                .into_values()
                .map(|(stage, _)| stage)
                .collect();
            (state.is_ready(), stages)
        }
    });
    tokio::select! {
        result = client.start_autosharded() => panic!("the client ended first: {result:?}"),
        () = run_gateway_watch(state.clone(), shards) => {}
        () = tokio::time::sleep(Duration::from_secs(300)) => {
            panic!("nobody noticed; ready={}", state.is_ready())
        }
    }
    let noticed = started.elapsed();
    assert_eq!(
        misled.await.expect("look at the dead connection"),
        (true, vec![ConnectionStage::Connected])
    );
    assert!(!state.is_ready());
    let at_least = TALKS_FOR + gateway_watch::MAX_SILENCE - Duration::from_secs(5);
    assert!(
        (at_least..at_least + Duration::from_secs(45)).contains(&noticed),
        "{noticed:?}"
    );
}
