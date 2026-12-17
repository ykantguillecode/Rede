//! Hub y agente de verdad, por un socket de verdad: si el hub se reinicia, el agente vuelve.

use rede_agent::{Snapshot, connect_loop};
use rede_core::protocol::Shares;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio::time::{sleep, timeout};

async fn devices(port: u16) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let req =
        format!("GET /api/devices HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out
}

async fn wait_online(port: u16) {
    timeout(Duration::from_secs(20), async {
        while !devices(port).await.contains(r#""online":true"#) {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("el agente no apareció conectado");
}

async fn start_hub(
    port: u16,
    dir: &Path,
) -> (u16, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, stopped) = oneshot::channel::<()>();
    let dir = dir.to_owned();
    let task = tokio::spawn(async move {
        rede_hub::serve_on(listener, dir, async {
            let _ = stopped.await;
        })
        .await
        .unwrap();
    });
    (port, stop, task)
}

#[tokio::test]
async fn el_agente_vuelve_tras_reiniciar_el_hub() {
    let t = tempfile::tempdir().unwrap();
    let (port, stop, hub) = start_hub(0, t.path()).await;
    let (_tx, rx) = watch::channel(Snapshot::new(format!("127.0.0.1:{port}"), Shares::new()));
    let agent = tokio::spawn(connect_loop(
        "pc1".into(),
        t.path().into(),
        t.path().into(),
        rx,
    ));
    wait_online(port).await;

    stop.send(()).unwrap();
    hub.await.unwrap();
    let (_, _stop, _hub) = start_hub(port, t.path()).await;
    wait_online(port).await;
    agent.abort();
}
