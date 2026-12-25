//! Descargas de extremo a extremo: hub y agente de verdad, emparejados y con sesión de verdad.
#![cfg(unix)]

use rede_core::config::Config;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

struct World {
    _t: tempfile::TempDir,
    home: PathBuf,
    user: PathBuf,
    docs: PathBuf,
    port: u16,
    cookie: String,
    stop: Option<oneshot::Sender<()>>,
    hub: tokio::task::JoinHandle<()>,
    agent: tokio::task::JoinHandle<std::io::Result<()>>,
}

/// Conexión TLS como la de un cliente que ya conoce la huella del hub.
async fn tls(port: u16, home: &std::path::Path) -> tokio_rustls::client::TlsStream<TcpStream> {
    let pin = rede_hub::tls::pin(home).unwrap();
    rede_agent::tls::connect(&format!("127.0.0.1:{port}"), Some(pin))
        .await
        .unwrap()
        .0
}

async fn raw(port: u16, home: &std::path::Path, request: &str) -> Vec<u8> {
    let mut s = tls(port, home).await;
    s.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    timeout(Duration::from_secs(30), s.read_to_end(&mut out))
        .await
        .unwrap()
        .unwrap();
    out
}

async fn open(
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
fn parse(out: Vec<u8>) -> (u16, String, Vec<u8>) {
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&out[..split]).to_lowercase();
    (
        head.split(' ').nth(1).unwrap().parse().unwrap(),
        head,
        out[split + 4..].to_vec(),
    )
}

async fn world() -> World {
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

async fn raw_get(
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
    async fn http(&self, method: &str, path: &str, extra: &str) -> (u16, String, Vec<u8>) {
        let extra = format!("{}{extra}", self.cookie);
        let mut s = open(self.port, &self.home, method, path, &extra).await;
        let mut out = Vec::new();
        timeout(Duration::from_secs(30), s.read_to_end(&mut out))
            .await
            .unwrap()
            .unwrap();
        parse(out)
    }

    async fn start(&self, path: &str) -> tokio_rustls::client::TlsStream<TcpStream> {
        open(self.port, &self.home, "GET", path, &self.cookie).await
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.agent.abort();
        self.hub.abort();
    }
}

#[tokio::test]
async fn descarga_entera_y_por_trozos() {
    let w = world().await;
    let data: Vec<u8> = (0..5_000_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(w.docs.join("video.bin"), &data).unwrap();
    let get = |extra: &'static str| w.http("GET", "/dl/pc/docs/video.bin", extra);

    let (status, _, body) = get("").await;
    assert_eq!(status, 200);
    assert!(body == data, "lo descargado no es igual al original");

    let (status, head, body) = get("Range: bytes=0-99\r\n").await;
    assert_eq!((status, &body[..]), (206, &data[..100]));
    assert!(head.contains("content-range: bytes 0-99/5000000"), "{head}");

    let (status, _, body) = get("Range: bytes=-1000\r\n").await;
    assert_eq!((status, &body[..]), (206, &data[data.len() - 1000..]));

    let (status, _, body) = get("Range: bytes=4000000-\r\n").await;
    assert_eq!(status, 206);
    assert!(body == data[4_000_000..]);

    let (status, head, _) = get("Range: bytes=9000000-\r\n").await;
    assert_eq!(status, 416);
    assert!(head.contains("content-range: bytes */5000000"), "{head}");

    let (status, _, body) = get("Range: bytes=0-1,5-6\r\n").await;
    assert_eq!((status, body.len()), (200, data.len()));

    let (status, head, body) = w.http("HEAD", "/dl/pc/docs/video.bin", "").await;
    assert_eq!((status, body.len()), (200, 0));
    assert!(head.contains("content-length: 5000000"), "{head}");
}

#[tokio::test]
async fn sin_sesion_no_se_descarga_nada() {
    let w = world().await;
    fs::write(w.docs.join("secreto.txt"), "no").unwrap();
    let (status, _, body) = raw_get(w.port, &w.home, "/dl/pc/docs/secreto.txt", "").await;
    assert_eq!(status, 401);
    assert!(!String::from_utf8_lossy(&body).contains("no\n"));
    let (status, ..) = raw_get(
        w.port,
        &w.home,
        "/dl/pc/docs/secreto.txt",
        "Cookie: rede_session=inventada\r\n",
    )
    .await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn lo_que_se_niega() {
    let w = world().await;
    fs::write(w.docs.join("canción.txt"), "la la").unwrap();
    fs::write(w.user.join("secreto.txt"), "no").unwrap();
    std::os::unix::fs::symlink(w.user.join("secreto.txt"), w.docs.join("atajo")).unwrap();
    let world = &w;
    let status = |path: &'static str| async move { world.http("GET", path, "").await.0 };

    let (code, _, body) = w.http("GET", "/dl/pc/docs/canci%C3%B3n.txt", "").await;
    assert_eq!((code, &body[..]), (200, "la la".as_bytes()));
    assert_eq!(status("/dl/pc/docs/../secreto.txt").await, 403);
    assert_eq!(status("/dl/pc/docs/..%2Fsecreto.txt").await, 403);
    assert_eq!(status("/dl/pc/docs/atajo").await, 403);
    assert_eq!(status("/dl/pc/docs/no-existe").await, 404);
    assert_eq!(status("/dl/pc/otra/canci%C3%B3n.txt").await, 404);

    // unshare corta en la siguiente petición, sin esperar a que se actualice ningún índice.
    let mut cfg = Config::load(&w.home, &w.user).unwrap();
    cfg.remove_share("docs").unwrap();
    cfg.save(&w.home).unwrap();
    assert_eq!(status("/dl/pc/docs/canci%C3%B3n.txt").await, 404);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancelar_suelta_el_archivo_y_la_plaza() {
    let w = world().await;
    let big = w.docs.join("grande.bin");
    fs::File::create(&big).unwrap().set_len(64 << 20).unwrap();
    let is_open = || {
        fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .any(|fd| fs::read_link(fd.path()).is_ok_and(|p| p == big))
    };
    // Más veces que plazas de descarga hay: si alguna no se liberase, acabaría en 503.
    for _ in 0..10 {
        let mut s = w.start("/dl/pc/docs/grande.bin").await;
        let mut start = [0u8; 4096];
        s.read_exact(&mut start).await.unwrap();
        assert!(start.starts_with(b"HTTP/1.1 200"));
        drop(s);
        timeout(Duration::from_secs(10), async {
            while is_open() {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("el agente sigue con el archivo abierto tras cancelar");
    }
}

#[tokio::test]
async fn unshare_corta_una_descarga_en_marcha() {
    let w = world().await;
    const SIZE: usize = 256 << 20;
    fs::File::create(w.docs.join("grande.bin"))
        .unwrap()
        .set_len(SIZE as u64)
        .unwrap();
    let mut s = w.start("/dl/pc/docs/grande.bin").await;
    let mut buf = vec![0u8; 64 << 10];
    s.read_exact(&mut buf[..4096]).await.unwrap();
    assert!(buf.starts_with(b"HTTP/1.1 200"));

    let mut cfg = Config::load(&w.home, &w.user).unwrap();
    cfg.remove_share("docs").unwrap();
    cfg.save(&w.home).unwrap();
    sleep(Duration::from_millis(1500)).await;

    let mut received = 4096;
    timeout(Duration::from_secs(20), async {
        while let Ok(n @ 1..) = s.read(&mut buf).await {
            received += n;
        }
    })
    .await
    .expect("la conexión no se cerró");
    assert!(received < SIZE, "se descargó entero a pesar del unshare");
}

#[tokio::test]
async fn olvidar_el_equipo_corta_una_descarga_en_marcha() {
    let w = world().await;
    const SIZE: usize = 256 << 20;
    fs::File::create(w.docs.join("grande.bin"))
        .unwrap()
        .set_len(SIZE as u64)
        .unwrap();
    let mut s = w.start("/dl/pc/docs/grande.bin").await;
    let mut buf = vec![0u8; 64 << 10];
    s.read_exact(&mut buf[..4096]).await.unwrap();

    rede_hub::auth::forget(&w.home, "pc").unwrap(); // lo que hace `rede forget pc`
    sleep(Duration::from_millis(3000)).await;

    let mut received = 4096;
    timeout(Duration::from_secs(20), async {
        while let Ok(n @ 1..) = s.read(&mut buf).await {
            received += n;
        }
    })
    .await
    .expect("la conexión no se cerró");
    assert!(received < SIZE, "se descargó entero a pesar del forget");
    let (_, _, body) = w.http("GET", "/api/devices", "").await;
    assert_eq!(String::from_utf8_lossy(&body), "[]");
}

#[tokio::test]
async fn el_agente_limita_sus_subidas() {
    let w = world().await;
    fs::File::create(w.docs.join("grande.bin"))
        .unwrap()
        .set_len(64 << 20)
        .unwrap();
    // Cuatro descargas que no se leen: el agente tiene cuatro subidas abiertas.
    let mut open_ones = Vec::new();
    for _ in 0..4 {
        let mut s = w.start("/dl/pc/docs/grande.bin").await;
        let mut start = [0u8; 4096];
        s.read_exact(&mut start).await.unwrap();
        open_ones.push(s);
    }
    let (status, ..) = w.http("GET", "/dl/pc/docs/grande.bin", "").await;
    assert_eq!(status, 503, "la quinta debía rechazarse");
    drop(open_ones);
}

#[tokio::test]
async fn el_hub_se_apaga_con_una_descarga_a_medias() {
    let mut w = world().await;
    fs::File::create(w.docs.join("grande.bin"))
        .unwrap()
        .set_len(64 << 20)
        .unwrap();
    let mut s = w.start("/dl/pc/docs/grande.bin").await;
    let mut start = [0u8; 4096];
    s.read_exact(&mut start).await.unwrap();
    // El cliente deja de leer pero no cierra.
    w.stop.take().unwrap().send(()).unwrap();
    timeout(Duration::from_secs(5), &mut w.hub)
        .await
        .expect("el hub no se apagó")
        .unwrap();
    drop(s);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn un_archivo_nuevo_aparece_en_segundos() {
    let w = world().await;
    let world = &w;
    let listed = |name: &'static str| async move {
        let (_, _, body) = world.http("GET", "/api/files/pc", "").await;
        String::from_utf8_lossy(&body).contains(name)
    };
    fs::write(w.docs.join("recien_llegado.txt"), "hola").unwrap();
    // El reescaneo periódico tarda hasta 10 s: si sale antes, es por el aviso del sistema.
    timeout(Duration::from_secs(6), async {
        while !listed("recien_llegado.txt").await {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("no apareció en 6 s");
    fs::remove_file(w.docs.join("recien_llegado.txt")).unwrap();
    timeout(Duration::from_secs(6), async {
        while listed("recien_llegado.txt").await {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("no desapareció en 6 s");
}

#[tokio::test]
async fn la_app_entra_lista_y_descarga() {
    use rede_agent::web::{self, Target};
    let w = world().await;
    // Con tilde descompuesta (como en macOS) y de varios trozos.
    let name = "cancio\u{301}n #1?.bin";
    let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(w.docs.join(name), &data).unwrap();
    let target = Target {
        addr: format!("127.0.0.1:{}", w.port),
        pin: rede_hub::tls::pin(&w.home).unwrap(),
    };
    let impostor = Target {
        pin: [0; 32],
        ..target.clone()
    };
    assert!(web::login(&impostor, "correcta-123").await.is_err());
    let err = web::login(&target, "mala-mala").await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    let cookie = web::login(&target, "correcta-123").await.unwrap();

    timeout(Duration::from_secs(20), async {
        loop {
            let files: rede_core::protocol::Shares =
                web::get_json(&target, &cookie, "/api/files/pc", 1 << 20)
                    .await
                    .unwrap();
            if files["docs"].iter().any(|f| f.path == name) {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();

    let out = tempfile::tempdir().unwrap();
    let to = out.path().join("copia.bin");
    let path = format!("/dl/pc/docs/{}", web::encode(name));
    let got = web::download(&target, &cookie, &path, &to, |_| {})
        .await
        .unwrap();
    assert_eq!(got, data.len() as u64);
    assert_eq!(fs::read(&to).unwrap(), data);

    // Al dejar de compartir, ni archivo ni restos.
    let mut cfg = Config::load(&w.home, &w.user).unwrap();
    cfg.remove_share("docs").unwrap();
    cfg.save(&w.home).unwrap();
    let gone = out.path().join("otra.bin");
    assert!(
        web::download(&target, &cookie, &path, &gone, |_| {})
            .await
            .is_err()
    );
    assert_eq!(fs::read_dir(out.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn un_archivo_enviado_aparece_solo_en_la_carpeta_de_entrada() {
    use rede_agent::web::{self, Target};
    let w = world().await;
    let inbox = w.user.join("recibido");
    fs::create_dir(&inbox).unwrap();
    let mut cfg = Config::load(&w.home, &w.user).unwrap();
    cfg.set_inbox(&w.home, &w.user, Some(&inbox)).unwrap();
    cfg.save(&w.home).unwrap();
    let target = Target {
        addr: format!("127.0.0.1:{}", w.port),
        pin: rede_hub::tls::pin(&w.home).unwrap(),
    };
    let cookie = web::login(&target, "correcta-123").await.unwrap();
    timeout(Duration::from_secs(20), async {
        loop {
            let devices: Vec<rede_core::protocol::DeviceView> =
                web::get_json(&target, &cookie, "/api/devices", 1 << 20)
                    .await
                    .unwrap();
            if devices.iter().any(|d| d.inbox) {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("no anunció que recibe");

    let out = tempfile::tempdir().unwrap();
    // Más que el límite por defecto del servidor (2 MB) y con tilde descompuesta, como en macOS.
    let name = "cancio\u{301}n #1?.bin";
    let data: Vec<u8> = (0..5_000_000u32).map(|i| (i % 251) as u8).collect();
    let from = out.path().join(name);
    fs::write(&from, &data).unwrap();
    let send = |from: PathBuf| {
        let (target, cookie) = (target.clone(), cookie.clone());
        async move { web::send_file(&target, &cookie, "pc", &from, |_| {}).await }
    };
    let saved = send(from.clone()).await.unwrap();
    assert_eq!(saved, "cancio\u{301}n #1.bin");
    assert_eq!(fs::read(inbox.join(&saved)).unwrap(), data);
    let again = send(from.clone()).await.unwrap();
    assert_eq!(again, "cancio\u{301}n #1 (2).bin");

    let hidden = out.path().join(".bashrc");
    fs::write(&hidden, "").unwrap();
    assert_eq!(send(hidden).await.unwrap(), "bashrc");
    assert_eq!(fs::read_dir(&inbox).unwrap().count(), 3, "sin temporales");

    // Apagar corta en el acto, aunque el hub aún crea que admite.
    let mut cfg = Config::load(&w.home, &w.user).unwrap();
    cfg.set_inbox(&w.home, &w.user, None).unwrap();
    cfg.save(&w.home).unwrap();
    assert!(send(from).await.is_err());
    assert_eq!(fs::read_dir(&inbox).unwrap().count(), 3);
}

#[tokio::test]
async fn una_descarga_a_medias_sigue_por_donde_iba() {
    use rede_agent::web::{self, Target};
    let w = world().await;
    let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(w.docs.join("grande.bin"), &data).unwrap();
    let target = Target {
        addr: format!("127.0.0.1:{}", w.port),
        pin: rede_hub::tls::pin(&w.home).unwrap(),
    };
    let cookie = web::login(&target, "correcta-123").await.unwrap();
    let path = "/dl/pc/docs/grande.bin";
    let (status, head, _) = w.http("HEAD", path, "").await;
    assert_eq!(status, 200, "{head}");
    let etag = head
        .split("etag: ")
        .nth(1)
        .expect("sin etag")
        .split('\r')
        .next()
        .unwrap()
        .to_owned();

    let out = tempfile::tempdir().unwrap();
    let to = out.path().join("copia.bin");
    let (part, note) = (
        out.path().join("copia.bin.part"),
        out.path().join("copia.bin.part.etag"),
    );
    let fetch = || async {
        let mut first = None;
        let got = web::download(&target, &cookie, path, &to, |n| {
            first.get_or_insert(n);
        })
        .await
        .unwrap();
        assert!(!part.exists() && !note.exists());
        (got, first.unwrap(), fs::read(&to).unwrap())
    };

    // Lo que hay a medias es de esta versión: se pide solo el resto.
    fs::write(&part, &data[..1_000_000]).unwrap();
    fs::write(&note, &etag).unwrap();
    let (got, started, copy) = fetch().await;
    assert_eq!((got, started), (3_000_000, 1_000_000));
    assert_eq!(copy, data);

    // De otra versión: desde cero, sin mezclar.
    fs::write(&part, "basura").unwrap();
    fs::write(&note, "\"otra\"").unwrap();
    let (_, started, copy) = fetch().await;
    assert_eq!(started, 0);
    assert_eq!(copy, data);

    // Más largo que el archivo.
    fs::write(&part, vec![0u8; 4_000_000]).unwrap();
    fs::write(&note, &etag).unwrap();
    assert_eq!(fetch().await.2, data);
}

/// Banco de velocidad en localhost: sirve para comparar antes y después, no como velocidad real
/// (hub, agente y cliente comparten CPU). Se lanza a mano:
/// `cargo test --release -p rede --test descarga banco -- --ignored --nocapture`
/// `BANCO_HILOS=1` se parece a un solo hilo.
#[test]
#[ignore = "banco de velocidad: se lanza a mano"]
fn banco() {
    let threads = std::env::var("BANCO_HILOS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_all()
        .build()
        .unwrap()
        .block_on(measure(threads));
}

async fn measure(threads: usize) {
    use rede_agent::web::{self, Target};
    use std::time::Instant;
    const BIG: u64 = 512 << 20;
    const SMALL: usize = 500;

    let w = world().await;
    let inbox = w.user.join("recibido");
    fs::create_dir(&inbox).unwrap();
    let mut cfg = Config::load(&w.home, &w.user).unwrap();
    cfg.set_inbox(&w.home, &w.user, Some(&inbox)).unwrap();
    cfg.save(&w.home).unwrap();
    fs::File::create(w.docs.join("grande.bin"))
        .unwrap()
        .set_len(BIG)
        .unwrap();
    for i in 0..SMALL {
        fs::write(w.docs.join(format!("p{i}.bin")), vec![7u8; 64 << 10]).unwrap();
    }
    let target = Target {
        addr: format!("127.0.0.1:{}", w.port),
        pin: rede_hub::tls::pin(&w.home).unwrap(),
    };
    let cookie = web::login(&target, "correcta-123").await.unwrap();
    timeout(Duration::from_secs(30), async {
        loop {
            let files: rede_core::protocol::Shares =
                web::get_json(&target, &cookie, "/api/files/pc", 8 << 20)
                    .await
                    .unwrap();
            let devices: Vec<rede_core::protocol::DeviceView> =
                web::get_json(&target, &cookie, "/api/devices", 1 << 20)
                    .await
                    .unwrap();
            if files["docs"].len() == SMALL + 1 && devices.iter().any(|d| d.inbox) {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("el índice no está listo");

    let out = tempfile::tempdir().unwrap();
    let report = |label: &str, bytes: u64, files: usize, since: Instant| {
        let s = since.elapsed().as_secs_f64();
        println!(
            "[{threads} hilos] {label}: {s:.2} s · {:.0} MB/s · {:.0} archivos/s",
            bytes as f64 / 1e6 / s,
            files as f64 / s
        );
    };

    let to = out.path().join("grande.bin");
    let t = Instant::now();
    web::download(&target, &cookie, "/dl/pc/docs/grande.bin", &to, |_| {})
        .await
        .unwrap();
    report("bajar 1 grande", BIG, 1, t);

    let t = Instant::now();
    let parts: Vec<_> = (0..4)
        .map(|i| {
            let (home, port, cookie) = (w.home.clone(), w.port, w.cookie.clone());
            tokio::spawn(async move {
                let range = format!(
                    "{cookie}Range: bytes={}-{}\r\n",
                    i * (BIG / 4),
                    (i + 1) * (BIG / 4) - 1
                );
                let mut s = open(port, &home, "GET", "/dl/pc/docs/grande.bin", &range).await;
                tokio::io::copy(&mut s, &mut tokio::io::sink())
                    .await
                    .unwrap();
            })
        })
        .collect();
    for p in parts {
        p.await.unwrap();
    }
    report("bajar 1 grande en 4 rangos (sin guardar)", BIG, 1, t);

    let small = (SMALL as u64) * (64 << 10);
    for width in [1usize, 3] {
        let dir = out.path().join(format!("ancho{width}"));
        fs::create_dir(&dir).unwrap();
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(width));
        let t = Instant::now();
        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..SMALL {
            let slot = gate.clone().acquire_owned().await.unwrap();
            let (target, cookie, to) = (target.clone(), cookie.clone(), dir.join(format!("{i}")));
            tasks.spawn(async move {
                let url = format!("/dl/pc/docs/p{i}.bin");
                web::download(&target, &cookie, &url, &to, |_| {})
                    .await
                    .unwrap();
                drop(slot);
            });
        }
        while let Some(r) = tasks.join_next().await {
            r.unwrap();
        }
        report(
            &format!("bajar {SMALL} pequeños, {width} a la vez"),
            small,
            SMALL,
            t,
        );
    }

    let from = out.path().join("grande.bin");
    let t = Instant::now();
    web::send_file(&target, &cookie, "pc", &from, |_| {})
        .await
        .unwrap();
    report("enviar 1 grande", BIG, 1, t);

    for width in [1usize, 2] {
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(width));
        let t = Instant::now();
        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..SMALL {
            let slot = gate.clone().acquire_owned().await.unwrap();
            let (target, cookie) = (target.clone(), cookie.clone());
            let from = w.docs.join(format!("p{i}.bin"));
            tasks.spawn(async move {
                web::send_file(&target, &cookie, "pc", &from, |_| {})
                    .await
                    .unwrap();
                drop(slot);
            });
        }
        while let Some(r) = tasks.join_next().await {
            r.unwrap();
        }
        report(
            &format!("enviar {SMALL} pequeños, {width} a la vez"),
            small,
            SMALL,
            t,
        );
    }
}

#[tokio::test]
async fn varios_a_la_vez_y_de_equipo_a_equipo() {
    use rede_agent::web::{self, Target};
    let w = world().await;
    let inbox = w.user.join("recibido");
    fs::create_dir(&inbox).unwrap();
    let mut cfg = Config::load(&w.home, &w.user).unwrap();
    cfg.set_inbox(&w.home, &w.user, Some(&inbox)).unwrap();
    cfg.save(&w.home).unwrap();
    for i in 0..20u8 {
        fs::write(w.docs.join(format!("{i}.bin")), vec![i; 100_000]).unwrap();
    }
    let target = Target {
        addr: format!("127.0.0.1:{}", w.port),
        pin: rede_hub::tls::pin(&w.home).unwrap(),
    };
    let cookie = web::login(&target, "correcta-123").await.unwrap();
    timeout(Duration::from_secs(20), async {
        loop {
            let devices: Vec<rede_core::protocol::DeviceView> =
                web::get_json(&target, &cookie, "/api/devices", 1 << 20)
                    .await
                    .unwrap();
            if devices
                .iter()
                .any(|d| d.inbox && d.shares.get("docs") == Some(&20))
            {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();

    let out = tempfile::tempdir().unwrap();
    let mut failed = Vec::new();
    let left = rede_agent::batch::run(
        (0..20u8).collect(),
        3,
        &rede_agent::batch::WAITS,
        |i| {
            let (target, cookie) = (target.clone(), cookie.clone());
            let to = out.path().join(i.to_string());
            async move {
                let url = format!("/dl/pc/docs/{i}.bin");
                web::download(&target, &cookie, &url, &to, |_| {}).await?;
                Ok(true)
            }
        },
        |i, r| failed.extend(r.err().map(|e| format!("{i}: {e}"))),
    )
    .await;
    assert_eq!((left, failed), (0, Vec::<String>::new()));
    for i in 0..20u8 {
        assert_eq!(
            fs::read(out.path().join(i.to_string())).unwrap(),
            vec![i; 100_000]
        );
    }
    assert_eq!(
        fs::read_dir(out.path()).unwrap().count(),
        20,
        "sin temporales"
    );

    // Del hub a la bandeja de un equipo, sin pasar por disco, y con otro nombre.
    let mut moved = 0;
    let saved = web::forward(
        &target,
        &cookie,
        "/dl/pc/docs/7.bin",
        "pc",
        "Fotos - 7.bin",
        |n| moved = n,
    )
    .await
    .unwrap();
    assert_eq!((saved.as_str(), moved), ("Fotos - 7.bin", 100_000));
    assert_eq!(fs::read(inbox.join(saved)).unwrap(), vec![7u8; 100_000]);
}

#[test]
fn una_carpeta_para_enviar_sin_ocultos_ni_enlaces() {
    let t = tempfile::tempdir().unwrap();
    fs::create_dir_all(t.path().join("a/.git")).unwrap();
    fs::write(t.path().join("a/uno"), "1").unwrap();
    fs::write(t.path().join("a/.git/config"), "secreto").unwrap();
    fs::write(t.path().join(".env"), "secreto").unwrap();
    std::os::unix::fs::symlink("/etc/hostname", t.path().join("enlace")).unwrap();
    let files = rede_agent::list_folder(t.path()).unwrap();
    assert_eq!(files, [("a/uno".to_owned(), 1)]);
}

/// Lo que el hub cuenta para entrar en el agente: (dirección, huella, pedido).
async fn offer(w: &World, file: &str) -> (String, [u8; 32], String) {
    let extra = "Content-Length: 0\r\n";
    let (status, _, body) = w
        .http("POST", &format!("/api/direct/pc/docs/{file}"), extra)
        .await;
    assert_eq!(status, 200);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let text = |key: &str| json[key].as_str().unwrap().to_owned();
    (
        text("addr"),
        rede_core::auth::from_hex32(&text("pin")).unwrap(),
        text("token"),
    )
}

/// Una petición al agente, sin sesión ninguna.
async fn ask_agent(
    addr: &str,
    pin: [u8; 32],
    token: &str,
) -> tokio_rustls::client::TlsStream<TcpStream> {
    let mut s = rede_agent::tls::connect(addr, Some(pin)).await.unwrap().0;
    let req = format!("GET /direct/{token} HTTP/1.1\r\nHost: {addr}\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    s
}

async fn read_all(mut s: tokio_rustls::client::TlsStream<TcpStream>) -> Vec<u8> {
    let mut out = Vec::new();
    // Un corte a mitad puede salir como error: lo leído hasta ahí es lo que interesa.
    let _ = timeout(Duration::from_secs(30), s.read_to_end(&mut out))
        .await
        .unwrap();
    out
}

#[tokio::test]
async fn bajada_directa_del_agente_sin_pasar_por_el_hub() {
    use rede_agent::web::{self, Target};
    rede_hub::direct::ON_LOOPBACK.store(true, std::sync::atomic::Ordering::Relaxed);
    let w = world().await;
    let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(w.docs.join("grande.bin"), &data).unwrap();
    let target = Target {
        addr: format!("127.0.0.1:{}", w.port),
        pin: rede_hub::tls::pin(&w.home).unwrap(),
    };
    let cookie = web::login(&target, "correcta-123").await.unwrap();
    let out = tempfile::tempdir().unwrap();
    let to = out.path().join("copia.bin");
    let mut direct = 0;
    let mut told = || direct += 1;
    let url = "/dl/pc/docs/grande.bin";
    web::download_direct(&target, &cookie, url, &to, |_| {}, &mut told)
        .await
        .unwrap();
    assert_eq!(direct, 1, "no fue directo");
    assert_eq!(fs::read(&to).unwrap(), data);

    // Sin el pedido no hay nada, y no se gasta; con él, una sola vez.
    let (addr, pin, token) = offer(&w, "grande.bin").await;
    let (status, _, _) = parse(read_all(ask_agent(&addr, pin, &"0".repeat(32)).await).await);
    assert_eq!(status, 404);
    let (status, _, body) = parse(read_all(ask_agent(&addr, pin, &token).await).await);
    assert!(status == 200 && body == data);
    assert!(rede_agent::tls::connect(&addr, Some(pin)).await.is_err());
    // Con otra huella no se entra.
    let (addr, _, _) = offer(&w, "grande.bin").await;
    assert!(
        rede_agent::tls::connect(&addr, Some([0; 32]))
            .await
            .is_err()
    );

    // `unshare` corta una bajada directa a medias, y también la siguiente.
    fs::File::create(w.docs.join("enorme.bin"))
        .unwrap()
        .set_len(256 << 20)
        .unwrap();
    let (addr, pin, token) = offer(&w, "enorme.bin").await;
    let (late_addr, late_pin, late_token) = offer(&w, "grande.bin").await;
    let mut s = ask_agent(&addr, pin, &token).await;
    let mut start = [0u8; 4096];
    s.read_exact(&mut start).await.unwrap();
    let mut cfg = Config::load(&w.home, &w.user).unwrap();
    cfg.remove_share("docs").unwrap();
    cfg.save(&w.home).unwrap();
    sleep(Duration::from_millis(1200)).await;
    assert!(read_all(s).await.len() < 256 << 20);
    let (status, ..) = parse(read_all(ask_agent(&late_addr, late_pin, &late_token).await).await);
    assert_eq!(status, 404);
}
