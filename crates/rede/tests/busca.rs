//! La búsqueda en el contenido, con un hub y un agente de verdad.
#![cfg(unix)]

mod comun;

use comun::*;
use rede_core::config::Config;
use rede_core::protocol::SearchResults;
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::time::{sleep, timeout};

async fn find(w: &World, query: &str) -> SearchResults {
    let (status, _, body) = w.http("GET", &format!("/api/search?q={query}"), "").await;
    assert_eq!(status, 200);
    serde_json::from_slice(&body).unwrap()
}

async fn until(w: &World, query: &str, paths: &[&str]) {
    timeout(Duration::from_secs(40), async {
        loop {
            let found = find(w, query).await;
            if found
                .hits
                .iter()
                .map(|h| h.path.as_str())
                .eq(paths.iter().copied())
            {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("no ha salido");
}

fn set(w: &World, change: impl FnOnce(&mut Config)) {
    let _lock = rede_core::config::lock(&w.home).unwrap();
    let mut cfg = Config::load(&w.home, &w.user).unwrap();
    change(&mut cfg);
    cfg.save(&w.home).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn se_busca_dentro_y_dejar_de_compartir_lo_oculta_al_momento() {
    let w = world().await;
    fs::write(w.docs.join("poema.txt"), "Una canción, CANCIÓN.").unwrap();
    fs::write(
        w.docs.join("otro.md"),
        "la cancio\u{301}n y bastantes palabras más",
    )
    .unwrap();
    // Sin encender, nadie contesta.
    let found = find(&w, "cancion").await;
    assert!(found.hits.is_empty() && found.skipped == ["pc"]);
    assert!(!w.home.join("index").exists());
    assert_eq!(
        raw_get(w.port, &w.home, "/api/search?q=algo", "").await.0,
        401
    );

    set(&w, |cfg| cfg.index = true);
    until(&w, "Canci%C3%B3n", &["poema.txt", "otro.md"]).await;
    assert_eq!(find(&w, "cancion").await.searched, ["pc"]);
    // Lo borrado deja de salir aunque el índice aún no se haya enterado.
    fs::remove_file(w.docs.join("poema.txt")).unwrap();
    let found = find(&w, "cancion").await;
    assert!(found.hits.iter().all(|h| h.path != "poema.txt"));

    set(&w, |cfg| cfg.remove_share("docs").unwrap());
    assert!(find(&w, "cancion").await.hits.is_empty());
    // Y sus datos se van del disco.
    timeout(Duration::from_secs(20), async {
        loop {
            let left = fs::read_dir(w.home.join("index"))
                .unwrap()
                .flatten()
                .any(|f| {
                    let bytes = fs::read(f.path()).unwrap_or_default();
                    bytes.windows(7).any(|b| b == b"cancion")
                });
            if !left {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("sigue en el índice");

    set(&w, |cfg| cfg.index = false);
    timeout(Duration::from_secs(20), async {
        while w.home.join("index").exists() {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("el índice sigue ahí");
}

/// El proceso hijo de verdad, como lo llama el agente.
fn extract(kind: &str, input: &[u8]) -> (bool, String) {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(input).unwrap();
    std::io::Seek::rewind(&mut file).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rede"))
        .args([rede_agent::EXTRACT, kind])
        .stdin(file)
        .stderr(Stdio::null())
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

/// Un PDF de una página con `text`, con su tabla de referencias.
fn pdf(text: &str) -> Vec<u8> {
    let stream = format!("BT /F1 24 Tf 72 720 Td ({text}) Tj ET");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    let mut out = "%PDF-1.4\n".to_owned();
    let mut at = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        at.push(out.len());
        out += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
    }
    let xref = out.len();
    out += "xref\n0 6\n0000000000 65535 f \n";
    for offset in at {
        out += &format!("{offset:010} 00000 n \n");
    }
    out += &format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n");
    out.into_bytes()
}

#[test]
fn el_hijo_lee_un_pdf_y_un_archivo_roto_solo_lo_rompe_a_el() {
    let (ok, text) = extract("pdf", &pdf("Hola mundo"));
    assert!(ok && text.contains("Hola mundo"), "{text:?}");
    for kind in ["pdf", "docx", "odt"] {
        assert!(!extract(kind, b"esto no es nada").0, "{kind}");
    }
}
