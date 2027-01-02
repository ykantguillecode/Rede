//! Bajada en varios tramos, de extremo a extremo.

mod comun;

use comun::world;
use rede_agent::web::{self, Target};
use std::fs;

const SIZE: usize = (64 << 20) + 12345;

/// Contenido que delata un trozo puesto donde no es.
fn content() -> Vec<u8> {
    (0..SIZE as u64)
        .map(|i| (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as u8)
        .collect()
}

#[test]
fn en_tramos_reanudando_y_con_unshare() {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(check());
}

async fn check() {
    let w = world().await;
    let data = content();
    fs::write(w.docs.join("grande.bin"), &data).unwrap();
    let target = Target {
        addr: format!("127.0.0.1:{}", w.port),
        pin: rede_hub::tls::pin(&w.home).unwrap(),
    };
    let cookie = web::login(&target, "correcta-123").await.unwrap();
    let url = "/dl/pc/docs/grande.bin";
    let to = w.user.join("copia.bin");
    let (part, map) = (
        w.user.join("copia.bin.part"),
        w.user.join("copia.bin.part.map"),
    );
    let size = SIZE as u64;

    // Medida (la de `rede bench`): falla si no va en tramos, así que esto prueba que los usa.
    web::bench(&target, &cookie, url, size, 4, false, Some(&to))
        .await
        .unwrap();

    let done = web::download_ranges(&target, &cookie, url, &to, size, 4, |_| {}, None)
        .await
        .unwrap();
    assert!(done.verified);
    assert!(fs::read(&to).unwrap() == data);
    assert!(!part.exists() && !map.exists());

    // A medias: la primera mitad ya está; solo se pide el resto.
    let res = w.start(url).await;
    let etag = etag_of(res).await;
    let half = SIZE / 2;
    let mut partial = vec![0; SIZE];
    partial[..half].copy_from_slice(&data[..half]);
    fs::write(&part, &partial).unwrap();
    let saved = serde_json::json!({
        "etag": etag, "size": size,
        "ranges": [[half, half], [half, SIZE]],
    });
    fs::write(&map, saved.to_string()).unwrap();
    fs::remove_file(&to).unwrap();
    let mut first = None;
    let seen = |n| {
        first.get_or_insert(n);
    };
    let done = web::download_ranges(&target, &cookie, url, &to, size, 4, seen, None)
        .await
        .unwrap();
    assert_eq!(first, Some(half as u64));
    assert!(done.verified && fs::read(&to).unwrap() == data);

    // Más bajadas a la vez que plazas tiene el agente: con menos tramos, pero llegan todas.
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..2 {
        let (target, cookie) = (target.clone(), cookie.clone());
        let to = w.user.join(format!("a{i}.bin"));
        tasks.spawn(async move {
            web::download_ranges(&target, &cookie, url, &to, size, 4, |_| {}, None).await
        });
    }
    while let Some(done) = tasks.join_next().await {
        assert!(done.unwrap().unwrap().verified);
    }

    // `unshare` corta al momento y no deja nada a medias.
    fs::write(&part, &partial).unwrap();
    fs::write(&map, saved.to_string()).unwrap();
    let mut cfg = rede_core::config::Config::load(&w.home, &w.user).unwrap();
    cfg.shares.clear();
    cfg.save(&w.home).unwrap();
    let gone = web::download_ranges(&target, &cookie, url, &to, size, 4, |_| {}, None).await;
    assert_eq!(gone.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    assert!(!part.exists() && !map.exists());
}

async fn etag_of(mut res: impl tokio::io::AsyncRead + Unpin) -> String {
    use tokio::io::AsyncReadExt;
    let mut head = vec![0; 2048];
    let mut n = 0;
    while !head[..n].windows(4).any(|w| w == b"\r\n\r\n") {
        n += res.read(&mut head[n..]).await.unwrap();
    }
    let head = String::from_utf8_lossy(&head[..n]).into_owned();
    let line = head.lines().find(|l| l.starts_with("etag: ")).unwrap();
    line["etag: ".len()..].to_owned()
}
