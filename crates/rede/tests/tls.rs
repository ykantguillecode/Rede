//! La identidad del hub: el agente solo habla con quien tenga la clave que fijó al emparejarse.
#![cfg(unix)]

use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

/// Arranca un hub con su propia carpeta; devuelve (carpeta, puerto).
async fn hub() -> (tempfile::TempDir, PathBuf, u16) {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().canonicalize().unwrap().join(".rede");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let h = home.clone();
    tokio::spawn(async move {
        rede_hub::serve_on(listener, h, vec![], std::future::pending())
            .await
            .unwrap();
    });
    // El certificado se crea al arrancar.
    timeout(Duration::from_secs(10), async {
        while rede_hub::tls::pin(&home).is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    (t, home, port)
}

#[tokio::test]
async fn otro_hub_con_otra_clave_se_rechaza() {
    let (_a, home_a, port_a) = hub().await;
    let (_b, home_b, port_b) = hub().await;
    let pin_a = rede_hub::tls::pin(&home_a).unwrap();
    // Con la huella correcta se conecta...
    rede_agent::tls::connect(&format!("127.0.0.1:{port_a}"), Some(pin_a))
        .await
        .unwrap();
    // ...y un hub distinto (otro certificado, otra clave) se rechaza sin llegar a hablarle.
    let err = rede_agent::tls::connect(&format!("127.0.0.1:{port_b}"), Some(pin_a))
        .await
        .map(|_| ())
        .expect_err("debía rechazarlo");
    assert_eq!(err.kind(), ErrorKind::PermissionDenied);
    assert!(
        err.to_string().contains("ha cambiado de identidad"),
        "{err}"
    );
    // La app enseña este mensaje: si llevara la huella del impostor, alguien la copiaría.
    let other = rede_core::auth::hex(&rede_hub::tls::pin(&home_b).unwrap());
    assert!(!err.to_string().contains(&other), "{err}");
}

#[tokio::test]
async fn si_la_huella_no_coincide_no_se_envia_el_codigo() {
    let (_t, home, port) = hub().await;
    let code = rede_hub::auth::issue_code(&home).unwrap();
    let agent = tempfile::tempdir().unwrap();
    let err = rede_agent::join(
        agent.path(),
        &format!("127.0.0.1:{port}"),
        Some("pc".into()),
        &code,
        |_| false,
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::PermissionDenied);
    assert!(!agent.path().join("agent.json").exists());
    // El código sigue sin gastar (nadie lo ha visto): ahora sí vale.
    rede_agent::join(
        agent.path(),
        &format!("127.0.0.1:{port}"),
        Some("pc".into()),
        &code,
        |_| true,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn la_huella_mostrada_es_la_que_se_fija() {
    let (_t, home, port) = hub().await;
    let shown = rede_core::auth::hex(&rede_hub::tls::pin(&home).unwrap());
    let code = rede_hub::auth::issue_code(&home).unwrap();
    let agent = tempfile::tempdir().unwrap();
    rede_agent::join(
        agent.path(),
        &format!("127.0.0.1:{port}"),
        Some("pc".into()),
        &code,
        |seen| seen == shown,
    )
    .await
    .unwrap();
    let saved = std::fs::read_to_string(agent.path().join("agent.json")).unwrap();
    assert!(saved.contains(&shown), "agent.json debe llevar la huella");
    // Renovar el certificado con más nombres conserva la clave, y la huella con ella.
    rede_hub::tls::ensure(&home, &["otra.lan".into()]).unwrap();
    assert_eq!(
        rede_core::auth::hex(&rede_hub::tls::pin(&home).unwrap()),
        shown
    );
}

#[tokio::test]
async fn http_en_claro_no_recibe_respuesta() {
    let (_t, _home, port) = hub().await;
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .unwrap();
    let mut out = Vec::new();
    let _ = timeout(Duration::from_secs(3), s.read_to_end(&mut out)).await;
    assert!(
        !String::from_utf8_lossy(&out).contains("HTTP/1.1 200"),
        "no debe servir nada en claro"
    );
}

#[tokio::test]
async fn sin_direccion_el_codigo_solo_va_al_hub_de_la_huella() {
    let (_a, home_a, port_a) = hub().await;
    let (_b, home_b, port_b) = hub().await;
    let found = |port: u16| rede_core::discover::Found {
        name: "pi".into(),
        addr: format!("127.0.0.1:{port}").parse().unwrap(),
    };
    let pin_a = rede_core::auth::hex(&rede_hub::tls::pin(&home_a).unwrap());
    let code_a = rede_hub::auth::issue_code(&home_a).unwrap();
    let agent = tempfile::tempdir().unwrap();
    // El hub equivocado va primero: se descarta sin mandarle nada.
    rede_agent::join_found(
        agent.path(),
        &[found(port_b), found(port_a)],
        Some("pc".into()),
        &code_a,
        &pin_a,
    )
    .await
    .unwrap();
    assert_eq!(rede_hub::auth::paired(&home_a).unwrap().len(), 1);
    assert!(rede_hub::auth::paired(&home_b).unwrap().is_empty());
}
