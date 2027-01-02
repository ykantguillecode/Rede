//! La cola de envío, con un hub y dos agentes de verdad: el destino apagado, encendido después, y
//! lo que no se debe poder hacer con lo encolado.
#![cfg(unix)]

mod comun;

use comun::*;
use rede_agent::outbox::{self, New, Source, State};
use rede_agent::web::Target;
use rede_core::config::Config;
use rede_core::device::Key;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

/// El segundo equipo, «otro», que recibe. Empieza apagado.
struct Other {
    home: PathBuf,
    user: PathBuf,
    inbox: PathBuf,
    agent: Option<JoinHandle<std::io::Result<()>>>,
}

impl Other {
    fn start(&mut self) {
        let (home, user) = (self.home.clone(), self.user.clone());
        self.agent = Some(tokio::spawn(rede_agent::run_in(home, user)));
    }

    fn received(&self, name: &str) -> Option<Vec<u8>> {
        fs::read(self.inbox.join(name)).ok()
    }
}

impl Drop for Other {
    fn drop(&mut self) {
        if let Some(agent) = self.agent.take() {
            agent.abort();
        }
    }
}

async fn until(what: impl Fn() -> bool) {
    timeout(Duration::from_secs(40), async {
        while !what() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("no ha pasado");
}

async fn until_devices(w: &World, has: &str) {
    timeout(Duration::from_secs(30), async {
        loop {
            let body = w.http("GET", "/api/devices", "").await.2;
            if String::from_utf8_lossy(&body).contains(has) {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("el hub no lo dice");
}

/// Empareja «otro», lo enciende una vez para que el hub lo conozca y lo apaga.
async fn other(w: &World) -> Other {
    let user = w.user.parent().unwrap().join("otro");
    let (home, inbox) = (user.join(".rede"), user.join("recibido"));
    fs::create_dir_all(&inbox).unwrap();
    let mut cfg = Config::default();
    cfg.set_inbox(&home, &user, Some(&inbox)).unwrap();
    cfg.save(&home).unwrap();
    let code = rede_hub::auth::issue_code(&w.home).unwrap();
    let hub = format!("127.0.0.1:{}", w.port);
    rede_agent::join(&home, &hub, Some("otro".into()), &code, |_| true)
        .await
        .unwrap();
    let mut other = Other {
        home,
        user,
        inbox,
        agent: None,
    };
    other.start();
    until_devices(w, r#""name":"otro","online":true"#).await;
    other.agent.take().unwrap().abort();
    until_devices(w, r#""name":"otro","online":false"#).await;
    other
}

fn cookie(w: &World) -> &str {
    w.cookie.trim_start_matches("Cookie: ").trim_end()
}

async fn queue(w: &World, source: Source, name: &str, size: u64) {
    let target = Target {
        addr: format!("127.0.0.1:{}", w.port),
        pin: rede_hub::tls::pin(&w.home).unwrap(),
    };
    let new = New {
        source,
        name: name.into(),
        size,
    };
    outbox::queue(&w.home, &target, cookie(w), "otro", vec![new])
        .await
        .unwrap();
}

async fn queue_file(w: &World, name: &str, content: &[u8]) -> PathBuf {
    let path = w.docs.join(name);
    fs::write(&path, content).unwrap();
    let (source, size) = Source::file(&path).unwrap();
    queue(w, source, name, size).await;
    path
}

fn on_hub(home: &Path) -> usize {
    let json: serde_json::Value =
        serde_json::from_slice(&fs::read(home.join("queue.json")).unwrap()).unwrap();
    json["items"].as_object().unwrap().len()
}

/// Lo apuntado que todavía no ha llegado.
fn waiting_on_hub(home: &Path) -> usize {
    let json: serde_json::Value =
        serde_json::from_slice(&fs::read(home.join("queue.json")).unwrap()).unwrap();
    let items = json["items"].as_object().unwrap();
    items.values().filter(|e| e["done"].is_null()).count()
}

#[tokio::test(flavor = "multi_thread")]
async fn llega_solo_cuando_se_enciende_aunque_se_reinicien_hub_y_emisor() {
    let mut w = world().await;
    let mut otro = other(&w).await;
    let path = queue_file(&w, "nota.txt", b"antes").await;
    assert_eq!((outbox::list(&w.home).len(), on_hub(&w.home)), (1, 1));

    w.agent.abort();
    w.stop.take().unwrap().send(()).unwrap();
    (&mut w.hub).await.unwrap();
    // Cambia mientras espera: se manda la versión de ahora.
    fs::write(&path, b"despues").unwrap();
    let listener = TcpListener::bind(("127.0.0.1", w.port)).await.unwrap();
    let home = w.home.clone();
    w.hub = tokio::spawn(async move {
        rede_hub::serve_on(listener, home, vec![], std::future::pending())
            .await
            .unwrap();
    });
    w.agent = tokio::spawn(rede_agent::run_in(w.home.clone(), w.user.clone()));
    otro.start();

    until(|| otro.received("nota.txt").is_some() && outbox::list(&w.home).is_empty()).await;
    assert_eq!(otro.received("nota.txt").unwrap(), b"despues");
    until(|| on_hub(&w.home) == 0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn el_pase_solo_vale_para_lo_que_encolo_y_a_quien() {
    let w = world().await;
    let otro = other(&w).await;
    queue_file(&w, "a.txt", b"a").await;
    let id = outbox::list(&w.home)[0].id.clone();
    let mine = Key::load(&w.home).unwrap().token;
    let theirs = Key::load(&otro.home).unwrap().token;
    let offer = async |token: &str, to: &str, id: &str, extra: &str| {
        let json = format!(r#"{{"id":"{id}","name":"a.txt","size":1,"stamp":"s"}}"#);
        let request = format!(
            "POST /agent/offer/{to} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\
             Authorization: Bearer {token}\r\n{extra}Content-Length: {}\r\n\r\n{json}",
            w.port,
            json.len()
        );
        let (status, head, _) = parse(raw(w.port, &w.home, &request).await);
        (status, head.contains("x-rede-queue: gone"))
    };
    let gone = (403, true);
    assert_eq!(offer(&theirs, "otro", &id, "").await, gone);
    assert_eq!(offer(&mine, "pc", &id, "").await, gone);
    assert_eq!(offer(&mine, "otro", &"ab".repeat(16), "").await, gone);
    let origin = "Origin: https://otra.example\r\n";
    assert_eq!(offer(&mine, "otro", &id, origin).await, (403, false));
    assert_eq!(offer("nada", "otro", &id, "").await.0, 401);
    // Con lo suyo sí pasa: el otro está apagado.
    assert_eq!(offer(&mine, "otro", &id, "").await, (503, false));
    // Y ni quitarlo puede otro, ni el pase sirve para el envío de la web.
    let delete = format!(
        "DELETE /api/queue/{id} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\
         Authorization: Bearer {theirs}\r\n\r\n",
        w.port
    );
    raw(w.port, &w.home, &delete).await;
    assert_eq!(on_hub(&w.home), 1);
    let send = format!(
        "POST /api/send/otro/a.txt HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\
         Authorization: Bearer {mine}\r\nx-rede-send: 1\r\nContent-Length: 1\r\n\r\nx",
        w.port
    );
    assert_eq!(parse(raw(w.port, &w.home, &send).await).0, 401);
    // Encolar pide las dos cosas: sin la sesión, el pase no autoriza nada.
    let add = format!(
        "POST /api/queue/otro HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\
         Authorization: Bearer {mine}\r\nx-rede-send: 1\r\nContent-Length: 2\r\n\r\n{{}}",
        w.port
    );
    assert_eq!(parse(raw(w.port, &w.home, &add).await).0, 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn olvidar_un_equipo_o_cambiar_la_contrasena_vacia_la_cola() {
    let w = world().await;
    let _otro = other(&w).await;
    queue_file(&w, "a.txt", b"a").await;
    rede_hub::auth::set_password(&w.home, "otra-distinta").unwrap();
    until(|| on_hub(&w.home) == 0).await;
    // Al agente le dicen que ya no: no lo reintenta para siempre.
    until(|| outbox::list(&w.home)[0].state == State::Failed).await;

    // La sesión se ha cerrado: otra para volver a encolar.
    let target = Target {
        addr: format!("127.0.0.1:{}", w.port),
        pin: rede_hub::tls::pin(&w.home).unwrap(),
    };
    let cookie = rede_agent::web::login(&target, "otra-distinta")
        .await
        .unwrap();
    let (source, size) = Source::file(&w.docs.join("a.txt")).unwrap();
    let new = New {
        source,
        name: "a.txt".into(),
        size,
    };
    outbox::queue(&w.home, &target, &cookie, "otro", vec![new])
        .await
        .unwrap();
    assert_eq!(on_hub(&w.home), 1);
    rede_hub::auth::forget(&w.home, "otro").unwrap();
    until(|| on_hub(&w.home) == 0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn lo_cancelado_o_cambiado_por_un_enlace_no_sale() {
    let w = world().await;
    let mut otro = other(&w).await;
    let secret = w.user.join("secreto");
    fs::write(&secret, "no").unwrap();

    let cancelled = queue_file(&w, "cancelado.txt", b"x").await;
    outbox::cancel(&w.home, &outbox::list(&w.home)[0].id)
        .await
        .unwrap();
    assert_eq!((outbox::list(&w.home).len(), on_hub(&w.home)), (0, 0));
    assert!(cancelled.exists());
    assert!(outbox::cancel(&w.home, "../agent").await.is_err());

    let linked = queue_file(&w, "enlace.txt", b"x").await;
    fs::remove_file(&linked).unwrap();
    std::os::unix::fs::symlink(&secret, &linked).unwrap();
    let folder = w.docs.join("carpeta");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("dentro.txt"), "x").unwrap();
    let source = Source::Folder {
        root: folder.canonicalize().unwrap(),
        rel: "dentro.txt".into(),
    };
    queue(&w, source, "dentro.txt", 1).await;
    fs::remove_file(folder.join("dentro.txt")).unwrap();
    std::os::unix::fs::symlink(&secret, folder.join("dentro.txt")).unwrap();
    // Este sí: para saber que la cola ha corrido.
    queue_file(&w, "bueno.txt", b"si").await;
    otro.start();

    until(|| otro.received("bueno.txt").is_some()).await;
    until(|| {
        let left = outbox::list(&w.home);
        left.len() == 2 && left.iter().all(|i| i.state == State::Failed)
    })
    .await;
    assert_eq!(fs::read_dir(&otro.inbox).unwrap().count(), 1);
}

type Conn = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

/// Encola `a.bin`, apaga el agente emisor (que no lo mande él) y enciende el destino.
async fn queued_by_hand(w: &World, all: &[u8]) -> (Other, String, String) {
    let mut otro = other(w).await;
    queue_file(w, "a.bin", all).await;
    let id = outbox::list(&w.home)[0].id.clone();
    let token = Key::load(&w.home).unwrap().token;
    w.agent.abort();
    otro.start();
    until_devices(w, r#""inbox":true"#).await;
    (otro, id, token)
}

/// El envío del emisor, escrito a mano, con `upto` bytes del archivo (y la huella si es todo).
async fn push(w: &World, id: &str, token: &str, name: &str, all: &[u8], upto: usize) -> Conn {
    let head = format!(
        "Authorization: Bearer {token}\r\nx-rede-transfer: {id}\r\nx-rede-offset: 0\r\n\
         x-rede-total: {}\r\nContent-Length: {}\r\n",
        all.len(),
        all.len() + 32
    );
    let path = format!("/agent/send/otro/{name}");
    let mut s = open(w.port, &w.home, "POST", &path, &head).await;
    s.write_all(&all[..upto]).await.unwrap();
    if upto == all.len() {
        s.write_all(blake3::hash(all).as_bytes()).await.unwrap();
    }
    s.flush().await.unwrap();
    s
}

async fn status(mut s: Conn) -> u16 {
    let mut out = Vec::new();
    let _ = timeout(Duration::from_secs(20), s.read_to_end(&mut out))
        .await
        .expect("sin respuesta");
    parse(out).0
}

fn files(dir: &Path) -> usize {
    fs::read_dir(dir).unwrap().count()
}

#[tokio::test(flavor = "multi_thread")]
async fn cortar_tras_el_ultimo_byte_no_deja_el_identificador_abierto() {
    let w = world().await;
    let all = vec![7u8; 100_000];
    let (otro, id, token) = queued_by_hand(&w, &all).await;
    // Con otro nombre que el autorizado, no.
    // Rechazados: solo la cabecera; en macOS seguir escribiendo da "Broken pipe".
    let wrong = push(&w, &id, &token, "otro.bin", &all, 0).await;
    assert_eq!(status(wrong).await, 403);
    // Se corta escribiendo (FIN) sin soltar la conexión: soltarla sin leer lo que manda TLS acaba
    // en RST, que puede tirar lo que el hub aún no ha leído.
    let mut cut = push(&w, &id, &token, "a.bin", &all, all.len()).await;
    cut.shutdown().await.unwrap();
    until(|| otro.received("a.bin").is_some() && waiting_on_hub(&w.home) == 0).await;
    let again = push(&w, &id, &token, "a.bin", &all, 0).await;
    assert_eq!(status(again).await, 403);
    // Pero quien perdió la respuesta se entera de que llegó, y al quitarlo se olvida.
    let json = format!(
        r#"{{"id":"{id}","name":"a.bin","size":{},"stamp":"s"}}"#,
        all.len()
    );
    let offer = format!(
        "POST /agent/offer/otro HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\
         Authorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{json}",
        w.port,
        json.len()
    );
    assert_eq!(parse(raw(w.port, &w.home, &offer).await).0, 208);
    let delete = format!(
        "DELETE /api/queue/{id} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\
         Authorization: Bearer {token}\r\n\r\n",
        w.port
    );
    raw(w.port, &w.home, &delete).await;
    assert_eq!(on_hub(&w.home), 0);
    assert_eq!(files(&otro.inbox), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn quitar_olvidar_o_cambiar_la_contrasena_corta_lo_que_va_a_medias() {
    let all = vec![7u8; 4 << 20];
    for how in ["delete", "password", "forget"] {
        let w = world().await;
        let (otro, id, token) = queued_by_hand(&w, &all).await;
        let s = push(&w, &id, &token, "a.bin", &all, all.len() / 2).await;
        until(|| otro.inbox.join(format!(".rede-{id}.part")).exists()).await;
        match how {
            "delete" => {
                let delete = format!(
                    "DELETE /api/queue/{id} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
                     Connection: close\r\nAuthorization: Bearer {token}\r\n\r\n",
                    w.port
                );
                raw(w.port, &w.home, &delete).await;
            }
            "password" => rede_hub::auth::set_password(&w.home, "otra-distinta").unwrap(),
            _ => rede_hub::auth::forget(&w.home, "pc").unwrap(),
        }
        // Contesta sin esperar al resto del archivo.
        assert_eq!(status(s).await, 502, "{how}");
        assert!(otro.received("a.bin").is_none(), "{how}");
    }
}
