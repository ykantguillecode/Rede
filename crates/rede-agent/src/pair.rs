//! Unirse a un hub con el código y la contraseña, sin copiar su huella: se comprueba sola.

use crate::{host_port, save_key, tls};
use futures_util::{SinkExt, StreamExt};
use rede_core::config::{self, validate_name};
use rede_core::discover::Found;
use rede_core::pake::{self, Msg};
use rede_core::tr;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{WebSocketStream, client_async_with_config};

/// Empareja con el hub de esa dirección. Devuelve el nombre con el que ha quedado registrado.
pub async fn pair(
    home: &Path,
    hub: &str,
    name: Option<String>,
    code: &str,
    password: &str,
) -> io::Result<String> {
    let mut proven = false;
    let tried = attempt(home, hub, name, code, password, &mut proven);
    // Tope total: un hub que solo mande pings no deja la orden colgada.
    timeout(Duration::from_secs(20), tried).await.map_err(|_| {
        io::Error::new(
            ErrorKind::TimedOut,
            tr!("the hub does not answer", "el hub no contesta"),
        )
    })?
}

/// Sin dirección: prueba los hubs de la red. La contraseña solo llega al que demuestra el código.
pub async fn pair_found(
    home: &Path,
    hubs: &[Found],
    name: Option<String>,
    code: &str,
    password: &str,
) -> io::Result<String> {
    let mut last = tr!(
        "none found (firewall?)",
        "no aparece ninguno (¿cortafuegos?)"
    );
    for hub in hubs {
        let addr = hub.addr.to_string();
        let mut ours = false;
        let tried = attempt(home, &addr, name.clone(), code, password, &mut ours);
        match timeout(Duration::from_secs(20), tried).await {
            Ok(Ok(name)) => return Ok(name),
            // Era el hub bueno y ha fallado otra cosa (contraseña, nombre...): no seguir probando.
            Ok(Err(e)) if ours => return Err(e),
            Ok(Err(e)) => last = format!("{addr}: {e}"),
            Err(_) => last = tr!("{addr}: no answer", "{addr}: no contesta"),
        }
    }
    Err(io::Error::new(
        ErrorKind::NotFound,
        tr!(
            "no hub accepted that code; {last}. You can also type the hub's address",
            "ningún hub reconoce ese código; {last}. También puedes escribir la dirección del hub"
        ),
    ))
}

fn denied(msg: String) -> io::Error {
    io::Error::new(ErrorKind::PermissionDenied, msg)
}

fn refused(status: u16) -> io::Error {
    denied(match status {
        400 => tr!(
            "the hub rejects that name; pick another one",
            "el hub no acepta ese nombre; elige otro"
        ),
        401 => tr!("wrong hub password", "la contraseña del hub no es esa"),
        403 => tr!(
            "wrong or expired code: invite the device again on the hub",
            "código incorrecto o caducado: vuelve a invitar al equipo desde el hub"
        ),
        409 => tr!(
            "a device with that name is already paired: pick another name, or forget it on the hub",
            "ya hay un equipo emparejado con ese nombre: elige otro, u olvídalo en el hub"
        ),
        429 => tr!(
            "too many attempts: wait a few minutes",
            "demasiados intentos: espera unos minutos"
        ),
        503 => tr!(
            "the hub has no password yet: set one on the hub first",
            "el hub todavía no tiene contraseña: ponle una primero"
        ),
        s => tr!("the hub answered {s}", "el hub contestó {s}"),
    })
}

async fn send<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    msg: &Msg,
) -> io::Result<()> {
    ws.send(Message::text(serde_json::to_string(msg)?))
        .await
        .map_err(io::Error::other)
}

async fn receive<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
) -> io::Result<Msg> {
    let silent = || {
        io::Error::new(
            ErrorKind::TimedOut,
            tr!("the hub does not answer", "el hub no contesta"),
        )
    };
    loop {
        let message = timeout(Duration::from_secs(12), ws.next())
            .await
            .map_err(|_| silent())?
            .ok_or_else(silent)?
            .map_err(io::Error::other)?;
        if let Message::Text(text) = message {
            return Ok(serde_json::from_str(&text)?);
        }
    }
}

/// `proven` queda a `true` cuando el hub ha demostrado que conoce el código.
async fn attempt(
    home: &Path,
    hub: &str,
    name: Option<String>,
    code: &str,
    password: &str,
    proven: &mut bool,
) -> io::Result<String> {
    let name = match name {
        Some(n) => n,
        None => config::hostname()?,
    };
    validate_name(&name)?;
    let host = host_port(hub).to_owned();
    // Una sola conexión: la huella que se ve aquí es la que entra en la comprobación y la que se fija.
    let (stream, seen) = tls::connect(&host, None).await?;
    let limits = WebSocketConfig::default()
        .max_message_size(Some(4096))
        .max_frame_size(Some(4096));
    let url = format!("wss://{host}/api/pair");
    let (mut ws, _) = timeout(
        Duration::from_secs(10),
        client_async_with_config(url, stream, Some(limits)),
    )
    .await
    .map_err(|_| {
        io::Error::new(
            ErrorKind::TimedOut,
            tr!("the hub does not answer", "el hub no contesta"),
        )
    })?
    .map_err(|e| match e {
        WsError::Http(r) if r.status().as_u16() == 404 => denied(tr!(
            "that hub is older: update Rede on the hub",
            "ese hub es antiguo: actualiza Rede en el hub"
        )),
        WsError::Http(r) => refused(r.status().as_u16()),
        e => io::Error::other(e.to_string()),
    })?;
    let (mine, spake) = pake::start_agent(&pake::secret(code), &name, &seen);
    send(
        &mut ws,
        &Msg::Start {
            name: name.clone(),
            spake,
        },
    )
    .await?;
    let (spake, proof) = match receive(&mut ws).await? {
        Msg::Reply { spake, proof } => (spake, proof),
        Msg::Error { status } => return Err(refused(status)),
        _ => return Err(refused(500)),
    };
    // Si no cuadra, el código está mal o quien contesta no es el hub: no se le manda nada más.
    let key = mine
        .finish(&spake)
        .filter(|k| k.check_hub(&proof))
        .ok_or_else(|| {
            denied(tr!(
                "wrong code, or that is not your hub: the password was not sent",
                "código incorrecto, o ese no es tu hub: no se ha enviado la contraseña"
            ))
        })?;
    *proven = true;
    let confirm = Msg::Confirm {
        proof: key.agent_proof(),
        password: password.to_owned(),
    };
    send(&mut ws, &confirm).await?;
    let token = match receive(&mut ws).await? {
        Msg::Done { token } => token,
        Msg::Error { status } => return Err(refused(status)),
        _ => return Err(refused(500)),
    };
    save_key(home, host, token, &seen)?;
    Ok(name)
}
