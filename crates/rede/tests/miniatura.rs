//! La miniatura de una foto, con el agente de verdad: es su propio binario el que la decodifica.
#![cfg(unix)]

mod comun;

use comun::*;
use std::fs;
use std::process::Command;
use std::time::Duration;
use tokio::time::{sleep, timeout};

#[tokio::test]
async fn una_miniatura_de_verdad() {
    let w = world().await;
    // El agente de la prueba va en el mismo proceso y no puede lanzarse a sí mismo.
    w.agent.abort();
    image::RgbImage::new(1200, 900)
        .save(w.docs.join("foto.png"))
        .unwrap();
    fs::write(w.docs.join("rota.png"), "no es una foto").unwrap();
    let mut agent = Command::new(env!("CARGO_BIN_EXE_rede"))
        .args(["agent", "--no-autostart"])
        .env("HOME", &w.user)
        .env("REDE_HOME", &w.home)
        .spawn()
        .unwrap();

    let (status, head, body) = timeout(Duration::from_secs(30), async {
        loop {
            let got = w.http("GET", "/thumb/pc/docs/foto.png", "").await;
            if got.0 == 200 {
                return got;
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("no llegó la miniatura");
    let broken = w.http("GET", "/thumb/pc/docs/rota.png", "").await.0;
    let anonymous = raw_get(w.port, &w.home, "/thumb/pc/docs/foto.png", "")
        .await
        .0;
    let _ = agent.kill();
    let _ = agent.wait();

    assert_eq!(status, 200);
    assert!(head.contains("content-type: image/jpeg"), "{head}");
    assert!(body.starts_with(&[0xff, 0xd8]), "no es un JPEG");
    assert_eq!((broken, anonymous), (404, 401));
}
