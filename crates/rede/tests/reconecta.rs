//! Hub y agente de verdad, por un socket de verdad: si el hub se reinicia, el agente vuelve
//! solo, con el pase que ya tenía.
#![cfg(unix)]

use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

async fn tls(port: u16, home: &Path) -> tokio_rustls::client::TlsStream<TcpStream> {
    let pin = rede_hub::tls::pin(home).unwrap();
    rede_agent::tls::connect(&format!("127.0.0.1:{port}"), Some(pin))
        .await
        .unwrap()
        .0
}

async fn get(port: u16, home: &Path, path: &str, extra: &str) -> String {
    let mut s = tls(port, home).await;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n{extra}\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out
}

async fn login(port: u16, home: &Path) -> String {
    let mut s = tls(port, home).await;
    let body = "password=correcta-123";
    let req = format!(
        "POST /login HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
         Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let value = out
        .split("set-cookie: ")
        .nth(1)
        .expect("sin cookie")
        .split(';')
        .next()
        .unwrap();
    format!("Cookie: {value}\r\n")
}

async fn wait_online(port: u16, home: &Path, cookie: &str) {
    timeout(Duration::from_secs(20), async {
        while !get(port, home, "/api/devices", cookie)
            .await
            .contains(r#""online":true"#)
        {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("el agente no apareció conectado");
}

async fn start_hub(
    port: u16,
    home: &Path,
) -> (u16, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, stopped) = oneshot::channel::<()>();
    let home = home.to_owned();
    let task = tokio::spawn(async move {
        rede_hub::serve_on(listener, home, vec![], async {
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
    let home = t.path().canonicalize().unwrap().join(".rede");
    let (port, stop, hub) = start_hub(0, &home).await;
    rede_hub::auth::set_password(&home, "correcta-123").unwrap();
    // Se empareja de verdad: código -> POST /api/join -> agent.json.
    let code = rede_hub::auth::issue_code(&home).unwrap();
    let hub_addr = format!("127.0.0.1:{port}");
    rede_agent::join(&home, &hub_addr, Some("pc1".into()), &code, |_| true)
        .await
        .unwrap();
    let agent = tokio::spawn(rede_agent::run_in(home.clone(), t.path().into()));
    sleep(Duration::from_millis(1200)).await; // el hub relee la contraseña
    let cookie = login(port, &home).await;
    wait_online(port, &home, &cookie).await;

    stop.send(()).unwrap();
    hub.await.unwrap();
    let (_, _stop, _hub) = start_hub(port, &home).await;
    sleep(Duration::from_millis(1200)).await;
    // El hub nuevo no sabe nada de la sesión: hay que volver a entrar.
    let cookie = login(port, &home).await;
    wait_online(port, &home, &cookie).await;
    agent.abort();
}
