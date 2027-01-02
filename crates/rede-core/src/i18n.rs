//! Idioma y aspecto. Se guardan en `~/.rede/settings.json` y los leen todos los procesos
//! (terminal, agente, hub y app), para que hablen el mismo idioma. Por defecto, inglés.

use crate::config;
use serde::{Deserialize, Serialize};
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// Elige entre el texto en inglés y en español de España; admite los argumentos de `format!`.
#[macro_export]
macro_rules! tr {
    ($en:literal, $es:literal $(, $arg:expr)* $(,)?) => {
        if $crate::i18n::spanish() {
            format!($es $(, $arg)*)
        } else {
            format!($en $(, $arg)*)
        }
    };
}

static SPANISH: AtomicBool = AtomicBool::new(false);

pub fn spanish() -> bool {
    SPANISH.load(Ordering::Relaxed)
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// "en" o "es".
    pub lang: String,
    /// "system", "light" o "dark".
    pub theme: String,
    /// Bajar los archivos grandes en varios tramos a la vez.
    pub parts: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            lang: "en".into(),
            theme: "system".into(),
            parts: false,
        }
    }
}

/// Lo que no se entienda se queda en el valor por defecto.
pub fn load(home: &Path) -> Settings {
    let mut settings: Settings = std::fs::read(home.join("settings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let default = Settings::default();
    if !LANGS.contains(&settings.lang.as_str()) {
        settings.lang = default.lang;
    }
    if !THEMES.contains(&settings.theme.as_str()) {
        settings.theme = default.theme;
    }
    settings
}

const LANGS: [&str; 2] = ["en", "es"];
const THEMES: [&str; 3] = ["system", "light", "dark"];

pub fn save(home: &Path, settings: &Settings) -> io::Result<()> {
    if !LANGS.contains(&settings.lang.as_str()) || !THEMES.contains(&settings.theme.as_str()) {
        return Err(io::Error::new(ErrorKind::InvalidInput, "unknown setting"));
    }
    config::create_home(home)?;
    config::write_atomic(&home.join("settings.json"), &serde_json::to_vec(settings)?)?;
    SPANISH.store(settings.lang == "es", Ordering::Relaxed);
    Ok(())
}

/// Aplica el idioma guardado. Los procesos largos la repiten para enterarse de los cambios.
pub fn reload(home: &Path) {
    SPANISH.store(load(home).lang == "es", Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    // No prueba `save` con "es": cambiaría el idioma de los demás tests, que corren a la vez.
    #[test]
    fn por_defecto_ingles_y_no_admite_otros_valores() {
        let t = tempfile::tempdir().unwrap();
        assert_eq!(load(t.path()), Settings::default());
        assert_eq!(tr!("{} file", "{} archivo", 1), "1 file");
        let bad = Settings {
            lang: "fr".into(),
            ..Settings::default()
        };
        assert!(save(t.path(), &bad).is_err());
        std::fs::write(t.path().join("settings.json"), "{\"lang\":\"es\"}").unwrap();
        assert_eq!(load(t.path()).lang, "es");
        assert_eq!(load(t.path()).theme, "system");
        std::fs::write(t.path().join("settings.json"), "{\"lang\":\"fr\"}").unwrap();
        assert_eq!(load(t.path()), Settings::default());
    }
}
