//! Descargas de extremo a extremo: hub y agente de verdad, archivos de verdad.

use rede_agent::{Snapshot, connect_loop};
use rede_core::config::Config;
use rede_core::protocol::Shares;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio::time::{sleep, timeout};

struct World {
    _t: tempfile::TempDir,
    home: PathBuf,
    user: PathBuf,
    docs: PathBuf,
    port: u16,
    stop: Option<oneshot::Sender<()>>,
    hub: tokio::task::JoinHandle<()>,
    agent: tokio::task::JoinHandle<()>,
    _snap: watch::Sender<Snapshot>,
}

async fn open(port: u16, method: &str, path: &str, extra: &str) -> TcpStream {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n{extra}\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    s
}

/// (código, cabeceras en minúsculas, cuerpo)
async fn http(port: u16, method: &str, path: &str, extra: &str) -> (u16, String, Vec<u8>) {
    let mut s = open(port, method, path, extra).await;
    let mut out = Vec::new();
    timeout(Duration::from_secs(30), s.read_to_end(&mut out))
        .await
        .unwrap()
        .unwrap();
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&out[..split]).to_lowercase();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, head, out[split + 4..].to_vec())
}

async fn world() -> World {
    let t = tempfile::tempdir().unwrap();
    let user = t.path().canonicalize().unwrap().join("user");
    let docs = user.join("docs");
    fs::create_dir_all(&docs).unwrap();
    let home = user.join(".rede");
    let mut cfg = Config::default();
    cfg.add_share(&home, &user, &docs, None).unwrap();
    cfg.save(&home).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, stopped) = oneshot::channel::<()>();
    let dir = home.join("devices");
    let hub = tokio::spawn(async move {
        rede_hub::serve_on(listener, dir, async {
            let _ = stopped.await;
        })
        .await
        .unwrap();
    });
    let (snap, rx) = watch::channel(Snapshot::new(format!("127.0.0.1:{port}"), Shares::new()));
    let agent = tokio::spawn(connect_loop("pc".into(), home.clone(), user.clone(), rx));
    timeout(Duration::from_secs(10), async {
        while !String::from_utf8_lossy(&http(port, "GET", "/api/devices", "").await.2)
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
        stop: Some(stop),
        hub,
        agent,
        _snap: snap,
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
    let get = |extra: &'static str| http(w.port, "GET", "/dl/pc/docs/video.bin", extra);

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

    let (status, head, body) = http(w.port, "HEAD", "/dl/pc/docs/video.bin", "").await;
    assert_eq!((status, body.len()), (200, 0));
    assert!(head.contains("content-length: 5000000"), "{head}");
}

#[tokio::test]
async fn lo_que_se_niega() {
    let w = world().await;
    fs::write(w.docs.join("canción.txt"), "la la").unwrap();
    fs::write(w.user.join("secreto.txt"), "no").unwrap();
    std::os::unix::fs::symlink(w.user.join("secreto.txt"), w.docs.join("atajo")).unwrap();
    let status = |path: &'static str| async move { http(w.port, "GET", path, "").await.0 };

    let (code, _, body) = http(w.port, "GET", "/dl/pc/docs/canci%C3%B3n.txt", "").await;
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
        let mut s = open(w.port, "GET", "/dl/pc/docs/grande.bin", "").await;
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
    let mut s = open(w.port, "GET", "/dl/pc/docs/grande.bin", "").await;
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
async fn el_hub_se_apaga_con_una_descarga_a_medias() {
    let mut w = world().await;
    fs::File::create(w.docs.join("grande.bin"))
        .unwrap()
        .set_len(64 << 20)
        .unwrap();
    let mut s = open(w.port, "GET", "/dl/pc/docs/grande.bin", "").await;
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
