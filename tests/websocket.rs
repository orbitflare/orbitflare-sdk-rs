#![cfg(feature = "ws")]

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use orbitflare_sdk::{RetryPolicy, WsClientBuilder, WsSubscription};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;

use tokio::net::TcpStream;

type ServerStream = tokio_tungstenite::WebSocketStream<TcpStream>;
type ServerWrite = SplitSink<ServerStream, Message>;
type ServerRead = SplitStream<ServerStream>;

/// Every wait in this file is bounded by this, so a regression fails the test
/// instead of hanging CI.
const WAIT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn connect_fails_on_dead_endpoint() {
    let err = WsClientBuilder::new()
        .url("ws://localhost:1")
        .build()
        .await
        .err()
        .expect("expected error");
    assert!(matches!(err, orbitflare_sdk::Error::Transport(_)));
}

/// What the mock server saw on the wire, so the test can synchronise on
/// protocol events rather than sleeping.
#[derive(Debug, Clone)]
struct ServerEvent {
    conn: u32,
    method: String,
    params: Value,
    /// The subscription id the server answered this request with.
    assigned: u64,
}

struct MockState {
    connections: AtomicU32,
    events: mpsc::UnboundedSender<ServerEvent>,
}

impl MockState {
    fn connections(&self) -> u32 {
        self.connections.load(Ordering::SeqCst)
    }
}

struct MockServer {
    url: String,
    task: tokio::task::JoinHandle<()>,
    stop: watch::Sender<bool>,
    state: Arc<MockState>,
    events: mpsc::UnboundedReceiver<ServerEvent>,
}

impl MockServer {
    fn connections(&self) -> u32 {
        self.state.connections()
    }

    async fn shutdown(self) {
        let _ = self.stop.send(true);
        let _ = tokio::time::timeout(WAIT, self.task).await;
    }
}

/// Binds a loopback WebSocket server that answers the first request on each
/// connection with a subscription id of `conn * 10` and pushes one slot
/// notification per connection (`100` on the first, `200` on the second).
/// The first connection is closed once the test triggers `close_first`.
async fn serve(close_first: oneshot::Receiver<()>) -> MockServer {
    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let url = format!("ws://{}", listener.local_addr().expect("local_addr"));

    let (stop_tx, stop_rx) = watch::channel(false);
    let mut close_first = Some(close_first);
    let state = Arc::new(MockState {
        connections: AtomicU32::new(0),
        events: events_tx,
    });
    let accept_state = Arc::clone(&state);
    let mut accept_stop = stop_tx.subscribe();

    let task = tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                accepted = listener.accept() => accepted,
                _ = accept_stop.changed() => return,
            };
            let Ok((stream, _)) = accepted else {
                return;
            };
            let conn = accept_state.connections.fetch_add(1, Ordering::SeqCst) + 1;
            let close = if conn == 1 { close_first.take() } else { None };
            tokio::spawn(handle(
                stream,
                conn,
                Arc::clone(&accept_state),
                close,
                stop_rx.clone(),
            ));
        }
    });

    MockServer {
        url,
        task,
        stop: stop_tx,
        state,
        events: events_rx,
    }
}

async fn handle(
    stream: TcpStream,
    conn: u32,
    state: Arc<MockState>,
    close_after_first_update: Option<oneshot::Receiver<()>>,
    mut stop: watch::Receiver<bool>,
) {
    let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    let (mut write, mut read) = ws.split();

    // The first frame the SDK sends on a fresh connection is the subscribe
    // (or re-subscribe) it wants.
    let Some(request) = read_json(&mut read).await else {
        return;
    };
    let method = request
        .get("method")
        .and_then(|m| m.as_str())
        .unwrap_or_default()
        .to_string();
    let req_id = request.get("id").and_then(|i| i.as_u64()).unwrap_or(0);
    let params = request.get("params").cloned().unwrap_or(Value::Null);

    // A different server-assigned id per connection is the whole point: on
    // reconnect the SDK must remap the new id back to the original handle.
    let assigned = u64::from(conn) * 10;
    let _ = state.events.send(ServerEvent {
        conn,
        method,
        params,
        assigned,
    });

    respond(&mut write, req_id, assigned).await;
    notify(&mut write, assigned, u64::from(conn) * 100).await;

    match close_after_first_update {
        // Drop the first connection only once the test has seen its update.
        Some(close) => {
            let _ = tokio::time::timeout(WAIT, close).await;
        }
        // Keep later connections open until the test is finished with them.
        None => while !*stop.borrow_and_update() && stop.changed().await.is_ok() {},
    }

    let _ = write.send(Message::Close(None)).await;
    let _ = write.close().await;
}

async fn read_json(read: &mut ServerRead) -> Option<Value> {
    loop {
        let msg = match tokio::time::timeout(WAIT, read.next()).await {
            Ok(Some(Ok(msg))) => msg,
            _ => return None,
        };
        match msg {
            Message::Text(text) => return serde_json::from_str(text.as_str()).ok(),
            Message::Close(_) => return None,
            _ => continue,
        }
    }
}

async fn respond(write: &mut ServerWrite, req_id: u64, sub_id: u64) {
    let msg = json!({"jsonrpc": "2.0", "id": req_id, "result": sub_id});
    write
        .send(Message::text(msg.to_string()))
        .await
        .expect("send subscribe response");
}

async fn notify(write: &mut ServerWrite, sub_id: u64, slot: u64) {
    let msg = json!({
        "jsonrpc": "2.0",
        "method": "slotNotification",
        "params": {"result": slot, "subscription": sub_id},
    });
    write
        .send(Message::text(msg.to_string()))
        .await
        .expect("send slot notification");
}

async fn next_event(events: &mut mpsc::UnboundedReceiver<ServerEvent>) -> ServerEvent {
    tokio::time::timeout(WAIT, events.recv())
        .await
        .expect("timed out waiting for the server to see a request")
        .expect("mock server dropped its event channel")
}

async fn next_update(sub: &mut WsSubscription) -> Value {
    tokio::time::timeout(WAIT, sub.next())
        .await
        .expect("timed out waiting for a slot update")
        .expect("subscription closed")
}

#[tokio::test]
async fn slot_handle_receives_updates_after_reconnect_with_new_subscription_id() {
    let (close_first_tx, close_first_rx) = oneshot::channel();
    let mut server = serve(close_first_rx).await;

    let client = WsClientBuilder::new()
        .url(&server.url)
        .ping_interval_secs(60)
        .retry(RetryPolicy {
            initial_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(50),
            ..RetryPolicy::default()
        })
        .build()
        .await
        .expect("connect to loopback server");

    let mut sub = client.slot_subscribe().await.expect("slot_subscribe");

    // 1. First connection: the SDK subscribes, the server assigns id 10 and
    //    delivers one update, which the handle receives.
    let first = next_event(&mut server.events).await;
    assert_eq!(
        first.conn, 1,
        "expected the subscribe on the first connection"
    );
    assert_eq!(first.method, "slotSubscribe");
    assert_eq!(first.params, json!([]));
    assert_eq!(first.assigned, 10);
    assert_eq!(
        next_update(&mut sub).await,
        json!(100),
        "handle should receive the first connection's update"
    );

    // 2. Kill the first connection; the SDK must reconnect on its own.
    close_first_tx
        .send(())
        .expect("trigger close of first connection");

    // 3. Second connection: the SDK reissues slotSubscribe from the stored
    //    request, and the server answers with a *different* subscription id.
    let second = next_event(&mut server.events).await;
    assert_eq!(second.conn, 2, "expected a second connection");
    assert_eq!(
        second.method, "slotSubscribe",
        "SDK must reissue slotSubscribe on reconnect"
    );
    assert_eq!(
        second.params,
        json!([]),
        "reissued request must replay the original params"
    );
    assert_eq!(second.assigned, 20);
    assert_ne!(
        second.assigned, first.assigned,
        "server must assign a different subscription id"
    );

    // 4. The update addressed to the *new* subscription id must still reach
    //    the handle returned before the reconnect.
    assert_eq!(
        next_update(&mut sub).await,
        json!(200),
        "original handle should receive updates sent to the new subscription id"
    );

    assert_eq!(
        server.connections(),
        2,
        "reconnect should not need more than one extra connection"
    );

    server.shutdown().await;
}
