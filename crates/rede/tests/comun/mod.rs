//! Un hub y un agente de verdad, emparejados y con sesión, para las pruebas de extremo a extremo.
#![allow(dead_code)]

use rede_core::config::Config;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

pub struct World {
    pub _t: tempfile::TempDir,
    pub home: PathBuf,
    pub user: PathBuf,
    pub docs: PathBuf,
    pub port: u16,
    pub cookie: String,
    pub stop: Option<oneshot::Sender<()>>,
    pub hub: tokio::task::JoinHandle<()>,
    pub agent: tokio::task::JoinHandle<std::io::Result<()>>,
}

/// Conexión TLS como la de un cliente que ya conoce la huella del hub.
pub async fn tls(port: u16, home: &std::path::Path) -> tokio_rustls::client::TlsStream<TcpStream> {
    let pin = rede_hub::tls::pin(home).unwrap();
    rede_agent::tls::connect(&format!("127.0.0.1:{port}"), Some(pin))
        .await
        .unwrap()
        .0
}

pub async fn raw(port: u16, home: &std::path::Path, request: &str) -> Vec<u8> {
    let mut s = tls(port, home).await;
    s.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    timeout(Duration::from_secs(30), s.read_to_end(&mut out))
        .await
        .unwrap()
        .unwrap();
    out
}

pub async fn open(
    port: u16,
    home: &std::path::Path,
    method: &str,
    path: &str,
    extra: &str,
) -> tokio_rustls::client::TlsStream<TcpStream> {
    let mut s = tls(port, home).await;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n{extra}\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    s
}

/// (código, cabeceras en minúsculas, cuerpo)
pub fn parse(out: Vec<u8>) -> (u16, String, Vec<u8>) {
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&out[..split]).to_lowercase();
    (
        head.split(' ').nth(1).unwrap().parse().unwrap(),
        head,
        out[split + 4..].to_vec(),
    )
}

pub async fn world() -> World {
    let t = tempfile::tempdir().unwrap();
    let user = t.path().canonicalize().unwrap().join("user");
    let docs = user.join("docs");
    fs::create_dir_all(&docs).unwrap();
    // El hub y el agente comparten carpeta, como cuando corren en el mismo equipo.
    let home = user.join(".rede");
    let mut cfg = Config::default();
    cfg.add_share(&home, &user, &docs, None).unwrap();
    cfg.save(&home).unwrap();

    // Antes de arrancar el hub, que así lo lee al empezar.
    rede_hub::auth::set_password(&home, "correcta-123").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, stopped) = oneshot::channel::<()>();
    let hub_home = home.clone();
    let hub = tokio::spawn(async move {
        rede_hub::serve_on(listener, hub_home, vec![], async {
            let _ = stopped.await;
        })
        .await
        .unwrap();
    });

    let code = rede_hub::auth::issue_code(&home).unwrap();
    rede_agent::join(
        &home,
        &format!("127.0.0.1:{port}"),
        Some("pc".into()),
        &code,
        |_| true,
    )
    .await
    .unwrap();
    let agent = tokio::spawn(rede_agent::run_in(home.clone(), user.clone()));

    let body = "password=correcta-123";
    let login = format!(
        "POST /login HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
         Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let reply = String::from_utf8_lossy(&raw(port, &home, &login).await).to_lowercase();
    let value = reply
        .split("set-cookie: ")
        .nth(1)
        .expect("sin cookie")
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let cookie = format!("Cookie: {value}\r\n");

    timeout(Duration::from_secs(10), async {
        while !String::from_utf8_lossy(&raw_get(port, &home, "/api/devices", &cookie).await.2)
            .contains(r#""online":true"#)
        {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("el agente no conectó");
    World {
        _t: t,
        home,
        user,
        docs,
        port,
        cookie,
        stop: Some(stop),
        hub,
        agent,
    }
}

pub async fn raw_get(
    port: u16,
    home: &std::path::Path,
    path: &str,
    extra: &str,
) -> (u16, String, Vec<u8>) {
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n{extra}\r\n"
    );
    parse(raw(port, home, &req).await)
}

impl World {
    /// Una petición del navegador, ya con sesión.
    pub async fn http(&self, method: &str, path: &str, extra: &str) -> (u16, String, Vec<u8>) {
        let extra = format!("{}{extra}", self.cookie);
        let mut s = open(self.port, &self.home, method, path, &extra).await;
        let mut out = Vec::new();
        timeout(Duration::from_secs(30), s.read_to_end(&mut out))
            .await
            .unwrap()
            .unwrap();
        parse(out)
    }

    pub async fn start(&self, path: &str) -> tokio_rustls::client::TlsStream<TcpStream> {
        open(self.port, &self.home, "GET", path, &self.cookie).await
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.agent.abort();
        self.hub.abort();
    }
}
