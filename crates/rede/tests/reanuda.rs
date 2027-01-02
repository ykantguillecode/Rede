//! Envíos que se cortan y siguen, y archivos comprobados por su huella, con hub y agente de verdad.
#![cfg(unix)]

mod comun;

use comun::*;
use rede_agent::web::{self, Target};
use rede_core::config::Config;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::{sleep, timeout};
use tokio_rustls::rustls;

const ID: &str = "0123456789abcdef0123456789abcdef";
// El agente aparta cada envío por su número en todo el proceso: estos tests van de uno en uno.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn until(what: impl Fn() -> bool) {
    timeout(Duration::from_secs(30), async {
        while !what() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("no ha pasado");
}

fn target(w: &World) -> Target {
    Target {
        addr: format!("127.0.0.1:{}", w.port),
        pin: rede_hub::tls::pin(&w.home).unwrap(),
    }
}

/// Enciende la bandeja y espera a que el hub lo sepa.
async fn inbox(w: &World) -> PathBuf {
    let dir = w.user.join("recibido");
    fs::create_dir(&dir).unwrap();
    let mut cfg = Config::load(&w.home, &w.user).unwrap();
    cfg.set_inbox(&w.home, &w.user, Some(&dir)).unwrap();
    cfg.save(&w.home).unwrap();
    timeout(Duration::from_secs(20), async {
        loop {
            let body = w.http("GET", "/api/devices", "").await.2;
            if String::from_utf8_lossy(&body).contains(r#""inbox":true"#) {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("no anunció que recibe");
    dir
}

fn visible(dir: &Path) -> usize {
    fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .count()
}

fn data(len: u32) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// (código, cuerpo) de preguntar cuánto hay ya.
async fn offer(w: &World, size: usize) -> (u16, serde_json::Value) {
    let json = format!(r#"{{"id":"{ID}","name":"a.bin","size":{size},"stamp":"s"}}"#);
    let head = format!(
        "POST /api/offer/pc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\
         {}x-rede-send: 1\r\nContent-Length: {}\r\n\r\n{json}",
        w.port,
        w.cookie,
        json.len()
    );
    let (status, _, body) = parse(raw(w.port, &w.home, &head).await);
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

/// Empieza a mandar desde `offset` y escribe solo `upto` bytes del archivo (con la huella si se
/// llega al final).
async fn push(
    w: &World,
    all: &[u8],
    offset: usize,
    upto: usize,
) -> tokio_rustls::client::TlsStream<tokio::net::TcpStream> {
    let head = format!(
        "x-rede-send: 1\r\nx-rede-transfer: {ID}\r\nx-rede-offset: {offset}\r\n\
         x-rede-total: {}\r\nContent-Length: {}\r\n{}",
        all.len(),
        all.len() - offset + 32,
        w.cookie
    );
    let mut s = open(w.port, &w.home, "POST", "/api/resume/pc/a.bin", &head).await;
    s.write_all(&all[offset..upto]).await.unwrap();
    if upto == all.len() {
        s.write_all(blake3::hash(all).as_bytes()).await.unwrap();
    }
    s.flush().await.unwrap();
    s
}

async fn answer(mut s: tokio_rustls::client::TlsStream<tokio::net::TcpStream>) -> u16 {
    let mut out = Vec::new();
    let _ = timeout(Duration::from_secs(30), s.read_to_end(&mut out))
        .await
        .unwrap();
    parse(out).0
}

/// El `.part` de este envío, cuando ya tiene algo y ha dejado de recibirse.
async fn cut(w: &World, all: &[u8], dir: &Path) -> (PathBuf, usize) {
    let part = dir.join(format!(".rede-{ID}.part"));
    let s = push(w, all, 0, all.len() / 2).await;
    until(|| fs::metadata(&part).is_ok_and(|m| m.len() > 0)).await;
    drop(s);
    // En macOS el hub a veces no se entera de que se ha cerrado y lo suelta él a los 20 s sin
    // avance: hay que esperar más que eso.
    let have = timeout(Duration::from_secs(45), async {
        loop {
            let (status, body) = offer(w, all.len()).await;
            if status == 200 {
                return body["offset"].as_u64().unwrap() as usize;
            }
            assert_eq!(status, 429);
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert!(have > 0 && have <= all.len() / 2, "{have}");
    (part, have)
}

#[tokio::test]
async fn un_envio_cortado_sigue_por_donde_iba() {
    let _turn = TURN.lock().await;
    let w = world().await;
    let dir = inbox(&w).await;
    let all = data(4_000_000);
    assert_eq!(offer(&w, all.len()).await.1["offset"], 0);
    let (_, have) = cut(&w, &all, &dir).await;
    assert_eq!(visible(&dir), 0);
    assert_eq!(answer(push(&w, &all, have, all.len()).await).await, 201);
    assert_eq!(fs::read(dir.join("a.bin")).unwrap(), all);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "sin temporales");

    // Perder la respuesta y volver a intentarlo no lo repite.
    let (status, body) = offer(&w, all.len()).await;
    assert_eq!((status, body["name"].as_str()), (208, Some("a.bin")));
}

#[tokio::test]
async fn un_temporal_estropeado_no_llega_a_la_bandeja() {
    let _turn = TURN.lock().await;
    let w = world().await;
    let dir = inbox(&w).await;
    let all = data(4_000_000);
    offer(&w, all.len()).await;
    let (part, have) = cut(&w, &all, &dir).await;
    let mut bad = fs::read(&part).unwrap();
    bad[0] ^= 1;
    fs::write(&part, bad).unwrap();
    assert_eq!(answer(push(&w, &all, have, all.len()).await).await, 422);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);

    assert_eq!(offer(&w, all.len()).await.1["offset"], 0);
    assert_eq!(answer(push(&w, &all, 0, all.len()).await).await, 201);
    assert_eq!(fs::read(dir.join("a.bin")).unwrap(), all);
}

#[tokio::test]
async fn el_mismo_envio_dos_veces_a_la_vez_no() {
    let _turn = TURN.lock().await;
    let w = world().await;
    let dir = inbox(&w).await;
    let all = data(4_000_000);
    offer(&w, all.len()).await;
    let first = push(&w, &all, 0, all.len() / 2).await;
    until(|| dir.join(format!(".rede-{ID}.part")).exists()).await;
    assert_eq!(offer(&w, all.len()).await.0, 429);
    // Sin contenido: el hub contesta sin leerlo, y en macOS escribirlo daría «Broken pipe».
    assert_eq!(answer(push(&w, &all, 0, 0).await).await, 429);
    drop(first);
}

#[tokio::test]
async fn send_file_reanuda_solo_si_se_cae_quien_recibe() {
    let _turn = TURN.lock().await;
    let mut w = world().await;
    let dir = inbox(&w).await;
    let all = data(64 << 20);
    let from = w.user.join("grande.bin");
    fs::write(&from, &all).unwrap();
    let cookie = web::login(&target(&w), "correcta-123").await.unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sending = tokio::spawn({
        let (target, seen) = (target(&w), seen.clone());
        async move {
            web::send_file(&target, &cookie, "pc", &from, |n| {
                seen.lock().unwrap().push(n)
            })
            .await
        }
    });
    let some_arrived = || {
        fs::read_dir(&dir).unwrap().flatten().any(|e| {
            e.file_name().to_string_lossy().ends_with(".part")
                && e.metadata().is_ok_and(|m| m.len() > 1 << 20)
        })
    };
    until(some_arrived).await;
    w.agent.abort();
    sleep(Duration::from_millis(200)).await;
    w.agent = tokio::spawn(rede_agent::run_in(w.home.clone(), w.user.clone()));

    let name = timeout(Duration::from_secs(60), sending)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(dir.join(name)).unwrap(), all);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    let seen = seen.lock().unwrap();
    // El segundo intento no vuelve a empezar de cero.
    let started = seen.iter().position(|n| *n > 0).unwrap();
    assert!(seen[started..].iter().all(|n| *n > 0), "{seen:?}");
}

#[tokio::test]
async fn las_bajadas_se_comprueban_con_la_huella() {
    let _turn = TURN.lock().await;
    let w = world().await;
    let all = data(3_000_000);
    fs::write(w.docs.join("a.bin"), &all).unwrap();
    let target = target(&w);
    let cookie = web::login(&target, "correcta-123").await.unwrap();
    let path = "/dl/pc/docs/a.bin";
    let (_, head, _) = w.http("HEAD", path, "").await;
    let etag = head.split("etag: ").nth(1).unwrap();
    let etag = etag.split('\r').next().unwrap();

    // Un byte cambiado en lo que había a medias: se nota y se baja otra vez.
    let to = w.user.join("copia.bin");
    let mut bad = all[..1_000_000].to_vec();
    bad[0] ^= 1;
    fs::write(w.user.join("copia.bin.part"), bad).unwrap();
    fs::write(w.user.join("copia.bin.part.etag"), etag).unwrap();
    let got = web::download(&target, &cookie, path, &to, |_| {})
        .await
        .unwrap();
    assert!(got.verified);
    assert_eq!(fs::read(&to).unwrap(), all);

    let copies = [to.clone()];
    // Un archivo pequeño trae la huella consigo; un trozo, no.
    fs::write(w.docs.join("chico.txt"), "hola").unwrap();
    let head = w.http("GET", "/dl/pc/docs/chico.txt", "").await.1;
    let want = format!("x-rede-blake3: {}", blake3::hash(b"hola").to_hex());
    assert!(head.contains(&want), "{head}");
    let range = "Range: bytes=1-\r\n";
    let head = w.http("GET", "/dl/pc/docs/chico.txt", range).await.1;
    assert!(!head.contains("x-rede-blake3"), "{head}");

    let same = || web::same_file(&target, &cookie, path, &copies, all.len() as u64);
    assert_eq!(same().await.unwrap(), Some(true));
    let mut other = all.clone();
    other[5] ^= 1;
    fs::write(&to, other).unwrap();
    assert_eq!(same().await.unwrap(), Some(false));

    let hash = "/api/hash/pc/docs/a.bin";
    assert_eq!(raw_get(w.port, &w.home, hash, "").await.0, 401);
    assert_eq!(w.http("GET", hash, "").await.0, 200);
    let mut cfg = Config::load(&w.home, &w.user).unwrap();
    cfg.remove_share("docs").unwrap();
    cfg.save(&w.home).unwrap();
    assert_eq!(w.http("GET", hash, "").await.0, 404);
}

/// Un hub de antes no sabe de ofertas: se le manda el archivo entero, como siempre.
#[tokio::test]
async fn a_un_hub_antiguo_se_le_envia_como_antes() {
    let t = tempfile::tempdir().unwrap();
    rede_hub::tls::ensure(t.path(), &[]).unwrap();
    let acceptor = rede_hub::tls::acceptor(t.path()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Target {
        addr: listener.local_addr().unwrap().to_string(),
        pin: rede_hub::tls::pin(t.path()).unwrap(),
    };
    let hub = tokio::spawn(async move {
        let mut asked = Vec::new();
        let missing = "404 Not Found\r\nContent-Length: 0\r\n\r\n";
        let saved = "201 Created\r\nContent-Length: 12\r\n\r\n{\"name\":\"a\"}";
        let from_zero = "200 OK\r\nContent-Length: 13\r\n\r\n{\"offset\": 0}";
        // Un hub antiguo; luego uno nuevo, que se recuerda; y el mismo, bajado de versión.
        for reply in [missing, saved, from_zero, saved, missing, missing, saved] {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut s = acceptor.accept(tcp).await.unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            // Hasta el final de la petición: las dos acaban con su cuerpo.
            while !complete(&got) {
                let n = s.read(&mut buf).await.unwrap();
                assert!(n > 0);
                got.extend_from_slice(&buf[..n]);
            }
            s.write_all(format!("HTTP/1.1 {reply}").as_bytes())
                .await
                .unwrap();
            s.flush().await.unwrap();
            asked.push(String::from_utf8_lossy(&got).to_lowercase());
        }
        asked
    });
    let from = t.path().join("a");
    fs::write(&from, "hola").unwrap();
    let name = web::send_file(&target, "c=1", "pc", &from, |_| {})
        .await
        .unwrap();
    assert_eq!(name, "a");
    // Con la oferta recordada se va directo a la ruta reanudable; allí no existe y se vuelve atrás.
    for _ in 0..2 {
        web::send_file(&target, "c=1", "pc", &from, |_| {})
            .await
            .unwrap();
    }
    let asked = hub.await.unwrap();
    assert!(asked[4].starts_with("post /api/resume/pc/a"));
    assert!(asked[6].starts_with("post /api/send/pc/a"));
    assert!(!asked[6].contains("x-rede-transfer"));
}

/// ¿Ha llegado la petición entera? Cabeceras y tantos bytes de cuerpo como anuncian.
fn complete(got: &[u8]) -> bool {
    let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&got[..end]).to_lowercase();
    let length = head
        .split("content-length: ")
        .nth(1)
        .and_then(|v| v.split("\r\n").next()?.parse::<usize>().ok());
    got.len() >= end + 4 + length.unwrap_or(0)
}

/// Reanudar sesiones TLS no puede saltarse la huella: ni con otra pedida, ni si la clave cambia.
#[tokio::test]
async fn una_sesion_reanudada_no_se_salta_la_huella() {
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for t in [&first, &second] {
        rede_hub::tls::ensure(t.path(), &[]).unwrap();
    }
    let pin = rede_hub::tls::pin(first.path()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let mine = rede_hub::tls::acceptor(first.path()).unwrap();
    let other = rede_hub::tls::acceptor(second.path()).unwrap();
    tokio::spawn(async move {
        // Dos conexiones con la clave de siempre y, en la misma dirección, otra distinta.
        for acceptor in [&mine, &mine, &mine, &other] {
            let (tcp, _) = listener.accept().await.unwrap();
            if let Ok(mut s) = acceptor.accept(tcp).await {
                let _ = s.write_all(b"ok").await;
                let _ = s.shutdown().await;
            }
        }
    });
    let mut kinds = Vec::new();
    for _ in 0..2 {
        let (mut s, seen) = rede_agent::tls::connect(&addr, Some(pin)).await.unwrap();
        assert_eq!(seen, pin);
        // Leyendo llegan los billetes para reanudar.
        s.read_to_end(&mut Vec::new()).await.unwrap();
        kinds.push(s.get_ref().1.handshake_kind());
    }
    assert_eq!(kinds[1], Some(rustls::HandshakeKind::Resumed));
    for want in [[0; 32], pin] {
        let refused = rede_agent::tls::connect(&addr, Some(want)).await;
        assert_eq!(
            refused.err().map(|e| e.kind()),
            Some(std::io::ErrorKind::PermissionDenied)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn repetir_uno_que_ya_llego_no_lo_guarda_otra_vez() {
    let _turn = TURN.lock().await;
    let w = world().await;
    let dir = inbox(&w).await;
    let all = data(100_000);
    assert_eq!(answer(push(&w, &all, 0, all.len()).await).await, 201);
    // La segunda vez, sin contenido: el hub contesta sin leerlo.
    assert_eq!(answer(push(&w, &all, 0, 0).await).await, 201);
    assert_eq!(visible(&dir), 1);
}
