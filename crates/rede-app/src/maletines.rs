//! Maletines desde la ventana: activarlos, ver qué pasaría y aplicarlo. La carpeta se elige siempre
//! con el selector del sistema: la ventana web nunca da rutas.

use crate::archivos::Sesion;
use crate::commands::blocking;
use rede_agent::briefcase::{self, Update};
use rede_core::config::{self, Config, display_path};
use rede_core::tr;
use serde::Serialize;
use std::io;
use std::sync::{Mutex, PoisonError};
use tauri::{AppHandle, State};
use tauri_plugin_dialog::DialogExt;

type Answer<T> = Result<T, String>;

/// Lo último que se ha enseñado: se aplica eso y nada más.
#[derive(Default)]
pub struct Mirado(Mutex<Option<Update>>);

impl Mirado {
    fn swap(&self, new: Option<Update>) -> Option<Update> {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(&mut slot, new)
    }
}

#[derive(Serialize)]
pub struct Maletin {
    id: String,
    ruta: String,
    equipo: String,
    original: bool,
}

pub(crate) fn lista() -> io::Result<Vec<Maletin>> {
    let cfg = Config::load(&config::rede_home()?, &config::user_home()?)?;
    Ok(cfg
        .briefcases
        .into_iter()
        .map(|(id, b)| Maletin {
            id,
            ruta: display_path(&b.dir),
            equipo: b.peer,
            original: b.original,
        })
        .collect())
}

/// Pide la carpeta y activa el maletín. Con `codigo`, esta es la copia. Devuelve el código si es
/// nuevo (`None` también si no se elige carpeta).
#[tauri::command]
pub async fn maletin_nuevo(
    app: AppHandle,
    equipo: String,
    codigo: String,
) -> Answer<Option<String>> {
    blocking(move || {
        let Some(picked) = app.dialog().file().blocking_pick_folder() else {
            return Ok(None);
        };
        let dir = picked.into_path().map_err(io::Error::other)?;
        let (home, user) = (config::rede_home()?, config::user_home()?);
        let _lock = config::lock(&home)?;
        let mut cfg = Config::load(&home, &user)?;
        let codigo = Some(codigo.trim()).filter(|c| !c.is_empty());
        let (id, _) = cfg.add_briefcase(&home, &user, &dir, equipo.trim(), codigo)?;
        cfg.save(&home)?;
        Ok(codigo.is_none().then_some(id))
    })
    .await
}

#[tauri::command]
pub async fn maletin_quitar(id: String) -> Answer<()> {
    blocking(move || {
        let (home, user) = (config::rede_home()?, config::user_home()?);
        let _lock = config::lock(&home)?;
        let mut cfg = Config::load(&home, &user)?;
        cfg.remove_briefcase(&home, &id)?;
        cfg.save(&home)
    })
    .await
}

#[derive(Serialize)]
pub struct Vista {
    lineas: Vec<String>,
    muchos: bool,
}

#[tauri::command]
pub async fn maletin_ver(
    sesion: State<'_, Sesion>,
    mirado: State<'_, Mirado>,
    id: String,
) -> Answer<Vista> {
    mirado.swap(None);
    let entrada = sesion.current().ok_or_else(|| {
        tr!(
            "sign in to the hub first (Files)",
            "primero entra en el hub (Archivos)"
        )
    })?;
    let home = config::rede_home().map_err(|e| e.to_string())?;
    let user = config::user_home().map_err(|e| e.to_string())?;
    let found = briefcase::prepare(&home, &user, &id, &entrada.target, &entrada.cookie)
        .await
        .map_err(|e| sesion.failed(e))?;
    let vista = Vista {
        lineas: briefcase::describe(&found.plan, &found.peer),
        muchos: found.plan.mass,
    };
    mirado.swap(Some(found));
    Ok(vista)
}

#[tauri::command]
pub async fn maletin_aplicar(mirado: State<'_, Mirado>, muchos: bool) -> Answer<String> {
    let found = mirado.swap(None).ok_or_else(|| {
        tr!(
            "look at the changes again first",
            "primero vuelve a mirar los cambios"
        )
    })?;
    let done = found.apply(muchos).await.map_err(|e| e.to_string())?;
    let mut text = tr!("{} changes made", "{} cambios hechos", done.applied);
    if !done.failed.is_empty() {
        text = tr!(
            "{text}. Not done (nothing was lost, update again): {}",
            "{text}. Sin hacer (no se ha perdido nada, vuelve a actualizar): {}",
            done.failed.join("; ")
        );
    }
    Ok(text)
}
