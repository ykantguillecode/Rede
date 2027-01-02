//! Una carpeta entera en `.zip` desde la web.
#![cfg(unix)]

mod comun;

use comun::*;
use rede_core::config::Config;
use std::fs;
use std::io::{Cursor, Read};
use std::time::Duration;
use tokio::time::{sleep, timeout};

/// Quita los trozos de `Transfer-Encoding: chunked`.
fn dechunk(mut body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let end = body.windows(2).position(|w| w == b"\r\n").expect("cortado");
        let size = usize::from_str_radix(std::str::from_utf8(&body[..end]).unwrap(), 16).unwrap();
        if size == 0 {
            return out;
        }
        out.extend_from_slice(&body[end + 2..end + 2 + size]);
        body = &body[end + 4 + size..];
    }
}

#[tokio::test]
async fn una_carpeta_en_zip() {
    let w = world().await;
    let photos = w.docs.join("Foto");
    fs::create_dir_all(photos.join("año")).unwrap();
    fs::create_dir_all(w.docs.join("Fotos")).unwrap();
    let big: Vec<u8> = (0..2_000_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(photos.join("año/canción.bin"), &big).unwrap();
    fs::write(photos.join("vacío.txt"), "").unwrap();
    fs::write(photos.join(".oculto"), "no").unwrap();
    fs::write(w.docs.join("Fotos/otra.txt"), "no va").unwrap();

    let path = "/zip/pc/docs/Foto";
    timeout(Duration::from_secs(20), async {
        // El índice del agente tarda un momento en ver lo nuevo.
        loop {
            let list = w.http("GET", "/api/files/pc", "").await.2;
            let list = String::from_utf8_lossy(&list);
            if list.contains("otra.txt") && list.contains("vacío.txt") {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("el agente no vio los archivos");

    let (status, ..) = raw_get(w.port, &w.home, path, "").await;
    assert_eq!(status, 401);

    let (status, head, body) = w.http("GET", path, "").await;
    assert_eq!(status, 200, "{head}");
    assert!(head.contains("content-type: application/zip"), "{head}");
    let mut zip = zip::ZipArchive::new(Cursor::new(dechunk(&body))).unwrap();
    let mut names: Vec<String> = zip.file_names().map(|n| n.unwrap().into_owned()).collect();
    names.sort();
    assert_eq!(names, ["Foto/año/canción.bin", "Foto/vacío.txt"]);
    let mut got = Vec::new();
    zip.by_name("Foto/año/canción.bin")
        .unwrap()
        .read_to_end(&mut got)
        .unwrap();
    assert!(got == big, "el contenido no es igual");

    assert_eq!(w.http("GET", "/zip/pc/docs/..%2F..", "").await.0, 403);
    assert_eq!(w.http("GET", "/zip/pc/docs/no-existe", "").await.0, 404);
    let mut cfg = Config::load(&w.home, &w.user).unwrap();
    cfg.remove_share("docs").unwrap();
    cfg.save(&w.home).unwrap();
    // Aunque el hub aún tenga la lista, no entra ni un byte de lo que se dejó de compartir.
    let (status, _, body) = w.http("GET", path, "").await;
    if status == 200 {
        let zip = zip::ZipArchive::new(Cursor::new(dechunk(&body))).unwrap();
        assert!(zip.file_names().all(|n| {
            let n = n.unwrap();
            n.ends_with("-INCLUIDOS.txt") || n.ends_with("-INCLUDED.txt")
        }));
    } else {
        assert_eq!(status, 404);
    }
}
