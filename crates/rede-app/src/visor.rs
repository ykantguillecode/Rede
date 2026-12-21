//! El visor: sirve a la ventana, como `rede://localhost/v/<equipo>/<carpeta>/<ruta>`, trozos de los
//! archivos del hub (con `Range`, nunca el archivo entero salvo uno pequeño). La cookie del hub se queda
//! aquí; la ventana solo ve el trozo. Los archivos no son de fiar: solo salen los tipos que el navegador
//! enseña sin ejecutar nada, con el tipo que decidimos nosotros y `nosniff`.

use crate::archivos::{Sesion, download_path};
use percent_encoding::percent_decode_str;
use rede_agent::web;
use rede_core::config::{validate_name, validate_share_name};
use rede_core::path::rel_ok;
use std::io::ErrorKind;
use tauri::http::{Method, Request, Response, StatusCode, header};
use tauri::{AppHandle, Manager};

/// Lo que se da de una vez a un reproductor o a pdf.js.
const CHUNK: u64 = 2 << 20;
/// Lo máximo que se sirve entero (imágenes y texto, que no piden trozos).
const WHOLE: u64 = 48 << 20;

/// El tipo con el que se sirve cada extensión permitida. Lo demás no sale por aquí.
pub fn view_type(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        // En <img> un SVG no ejecuta scripts; la ventana nunca lo abre como documento.
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "wav" => "audio/wav",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "ogv" => "video/ogg",
        "mkv" => "video/x-matroska",
        "txt" | "md" | "markdown" | "log" | "csv" | "tsv" | "json" | "yml" | "yaml" | "ini"
        | "toml" | "xml" => "text/plain; charset=utf-8",
        _ => return None,
    })
}

/// Qué se pide al hub: la cabecera `Range` y si se espera el archivo entero.
#[derive(Debug, PartialEq)]
struct Plan {
    range: String,
    whole: bool,
}

/// Traduce el `Range` de la ventana a uno acotado: nunca más de `CHUNK` por petición.
/// Sin `Range` solo se sirve entero lo que el navegador necesita entero (imágenes); el resto, el primer trozo.
fn plan(header: Option<&str>, kind: &str) -> Option<Plan> {
    let Some(spec) = header else {
        let whole = kind.starts_with("image/") || kind.starts_with("text/");
        return Some(Plan {
            range: format!("bytes=0-{}", if whole { WHOLE } else { CHUNK } - 1),
            whole,
        });
    };
    let spec = spec.strip_prefix("bytes=").filter(|s| !s.contains(','))?;
    let (from, to) = spec.split_once('-')?;
    let range = if from.is_empty() {
        format!("bytes=-{}", to.parse::<u64>().ok()?.min(CHUNK))
    } else {
        let from: u64 = from.parse().ok()?;
        let end = to.parse().unwrap_or(u64::MAX).max(from);
        format!("bytes={from}-{}", end.min(from.saturating_add(CHUNK - 1)))
    };
    Some(Plan {
        range,
        whole: false,
    })
}

/// `(equipo, carpeta, ruta)` de `/v/<equipo>/<carpeta>/<ruta…>`, con cada trozo decodificado y comprobado.
fn parse(path: &str) -> Option<(String, String, String)> {
    let mut parts = path.strip_prefix("/v/")?.split('/').map(|p| {
        let text = percent_decode_str(p).decode_utf8().ok()?;
        (!text.contains('/')).then(|| text.into_owned())
    });
    let device = parts.next()??;
    let share = parts.next()??;
    let rel = parts.collect::<Option<Vec<_>>>()?.join("/");
    valid(&device, &share, &rel).then_some((device, share, rel))
}

/// Los tres trozos son nombres normales (el hub los vuelve a comprobar).
pub fn valid(device: &str, share: &str, rel: &str) -> bool {
    validate_name(device).is_ok() && validate_share_name(share).is_ok() && rel_ok(rel)
}

fn reply(status: StatusCode) -> Response<Vec<u8>> {
    let mut response = Response::new(Vec::new());
    *response.status_mut() = status;
    cors(&mut response);
    response
}

fn cors(response: &mut Response<Vec<u8>>) {
    let h = response.headers_mut();
    for (name, value) in [
        (header::ACCESS_CONTROL_ALLOW_ORIGIN.as_str(), "*"),
        (header::ACCESS_CONTROL_ALLOW_HEADERS.as_str(), "range"),
        (
            header::ACCESS_CONTROL_EXPOSE_HEADERS.as_str(),
            "content-range, accept-ranges, content-length",
        ),
        (header::X_CONTENT_TYPE_OPTIONS.as_str(), "nosniff"),
        (header::CACHE_CONTROL.as_str(), "no-store"),
        // Si algo abriera un archivo como documento, que no pueda ejecutar nada.
        ("content-security-policy", "sandbox; default-src 'none'"),
    ] {
        h.insert(
            header::HeaderName::from_bytes(name.as_bytes()).expect("nombre fijo"),
            header::HeaderValue::from_static(value),
        );
    }
}

pub async fn serve(app: AppHandle, request: Request<Vec<u8>>) -> Response<Vec<u8>> {
    answer(&app, &request).await.unwrap_or_else(reply)
}

async fn answer(
    app: &AppHandle,
    request: &Request<Vec<u8>>,
) -> Result<Response<Vec<u8>>, StatusCode> {
    if request.method() == Method::OPTIONS {
        return Ok(reply(StatusCode::NO_CONTENT));
    }
    if request.method() != Method::GET {
        return Err(StatusCode::METHOD_NOT_ALLOWED);
    }
    let (device, share, rel) = parse(request.uri().path()).ok_or(StatusCode::BAD_REQUEST)?;
    let kind = view_type(&rel).ok_or(StatusCode::UNSUPPORTED_MEDIA_TYPE)?;
    // Un `Range` que está pero no vale es un error, no «sin Range».
    let plan = match request.headers().get(header::RANGE) {
        None => plan(None, kind),
        Some(v) => v
            .to_str()
            .ok()
            .filter(|v| v.len() <= 100)
            .and_then(|v| plan(Some(v), kind)),
    }
    .ok_or(StatusCode::RANGE_NOT_SATISFIABLE)?;
    let sesion = app.state::<Sesion>();
    let entrada = sesion.current().ok_or(StatusCode::UNAUTHORIZED)?;
    let limit = if plan.whole { WHOLE } else { CHUNK } as usize;
    let piece = web::fetch_piece(
        &entrada.target,
        &entrada.cookie,
        &download_path(&device, &share, &rel),
        &plan.range,
        limit,
    )
    .await
    .map_err(|e| match e.kind() {
        ErrorKind::PermissionDenied => {
            sesion.failed(e);
            StatusCode::UNAUTHORIZED
        }
        ErrorKind::NotFound => StatusCode::NOT_FOUND,
        ErrorKind::NotConnected => StatusCode::SERVICE_UNAVAILABLE,
        ErrorKind::FileTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        _ => StatusCode::BAD_GATEWAY,
    })?;
    // El tamaño total sale de `Content-Range: bytes a-b/total`.
    let total = piece
        .content_range
        .as_deref()
        .and_then(|r| r.rsplit_once('/'))
        .and_then(|(_, t)| t.parse::<u64>().ok());
    let mut response = Response::new(piece.body.to_vec());
    let status = match (plan.whole, piece.status) {
        (_, StatusCode::RANGE_NOT_SATISFIABLE) => StatusCode::RANGE_NOT_SATISFIABLE,
        // Sin `Range` se devuelve entero, pero solo si cabe.
        (true, _) if total.is_some_and(|t| t > WHOLE) => return Err(StatusCode::PAYLOAD_TOO_LARGE),
        (true, _) => StatusCode::OK,
        (false, StatusCode::OK) => StatusCode::OK,
        (false, _) => StatusCode::PARTIAL_CONTENT,
    };
    *response.status_mut() = status;
    cors(&mut response);
    let h = response.headers_mut();
    h.insert(header::CONTENT_TYPE, header::HeaderValue::from_static(kind));
    h.insert(
        header::ACCEPT_RANGES,
        header::HeaderValue::from_static("bytes"),
    );
    if let Some(range) = piece
        .content_range
        .filter(|_| status != StatusCode::OK)
        .and_then(|r| header::HeaderValue::from_str(&r).ok())
    {
        h.insert(header::CONTENT_RANGE, range);
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solo_salen_tipos_que_el_navegador_enseña_sin_ejecutar() {
        assert_eq!(view_type("Foto.JPG"), Some("image/jpeg"));
        assert_eq!(view_type("notas.md"), Some("text/plain; charset=utf-8"));
        for no in [
            "a.html",
            "a.htm",
            "a.js",
            "a.exe",
            "a.xhtml",
            "a.svgz",
            "sin_extension",
            "a.php",
        ] {
            assert_eq!(view_type(no), None, "{no}");
        }
    }

    #[test]
    fn los_trozos_nunca_pasan_del_limite() {
        let p = |h| plan(Some(h), "audio/wav").unwrap().range;
        assert_eq!(p("bytes=0-99"), "bytes=0-99");
        assert_eq!(p("bytes=0-"), format!("bytes=0-{}", CHUNK - 1));
        assert_eq!(
            p("bytes=10-99999999999"),
            format!("bytes=10-{}", 10 + CHUNK - 1)
        );
        assert_eq!(p("bytes=-500"), "bytes=-500");
        assert_eq!(p("bytes=-99999999999"), format!("bytes=-{CHUNK}"));
        assert!(plan(Some("bytes=0-1,5-9"), "image/png").is_none());
        assert!(plan(Some("items=0-1"), "image/png").is_none());
        assert!(plan(Some("bytes=a-b"), "image/png").is_none());
        assert!(plan(None, "image/png").unwrap().whole);
        assert!(!plan(None, "application/pdf").unwrap().whole);
    }

    #[test]
    fn la_ruta_se_decodifica_y_se_comprueba() {
        assert_eq!(
            parse("/v/pc/4%C2%BA%20Biotec/a%20b/c%20d.pdf"),
            Some(("pc".into(), "4º Biotec".into(), "a b/c d.pdf".into()))
        );
        for mala in [
            "/v/pc/s/..%2Fx",
            "/v/pc/s/a/../b",
            "/v/pc/s/.oculto",
            "/v/pc/s/a%2Fb",
            "/v/pc",
            "/x/pc/s/a",
            "/v/pc/s//a",
            "/v/p%2Fc/s/a",
        ] {
            assert_eq!(parse(mala), None, "{mala}");
        }
    }
}
