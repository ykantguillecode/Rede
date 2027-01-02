//! La cuenta de cómo va una transferencia (bajada, envío o lote) y el aviso a la ventana.

use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tauri::ipc::Channel;

/// Cada cuánto se repinta: avisar en cada trozo saturaría la ventana.
const TICK: Duration = Duration::from_millis(250);

#[derive(Default)]
pub struct Cuenta {
    /// Bytes que ya están en su sitio, contando lo reanudado y lo que ya estaba.
    hecho: AtomicU64,
    /// Bytes que han cruzado la red ahora: de aquí sale la velocidad.
    movido: AtomicU64,
    total: AtomicU64,
    /// Archivos terminados.
    n: AtomicUsize,
    archivos: usize,
    /// Transferencias en marcha a la vez.
    conexiones: AtomicUsize,
    /// Cuántos han venido sin pasar por el hub.
    directas: AtomicUsize,
    /// Bajados sin poder comparar la huella.
    sin_comprobar: AtomicUsize,
    /// No se ha podido llegar al otro equipo: el resto de la operación va por el hub.
    sin_directo: AtomicBool,
    nombre: Mutex<String>,
}

/// Una foto de la cuenta, para la ventana.
#[derive(Serialize, Clone)]
pub struct Avance {
    hecho: u64,
    total: u64,
    movido: u64,
    n: usize,
    archivos: usize,
    conexiones: usize,
    directas: usize,
    nombre: String,
}

/// Las que están en marcha, para el panel: no recibe los avisos de la ventana que las lanzó.
static ACTIVAS: Mutex<Vec<Weak<Cuenta>>> = Mutex::new(Vec::new());

#[tauri::command]
pub fn transferencias() -> Vec<Avance> {
    let Ok(mut list) = ACTIVAS.lock() else {
        return Vec::new();
    };
    list.retain(|c| c.strong_count() > 0);
    list.iter()
        .filter_map(Weak::upgrade)
        .map(|c| c.foto())
        .collect()
}

impl Cuenta {
    pub fn new(archivos: usize, total: u64) -> Arc<Self> {
        let cuenta = Arc::new(Cuenta {
            archivos,
            total: total.into(),
            ..Cuenta::default()
        });
        if let Ok(mut list) = ACTIVAS.lock() {
            list.retain(|c| c.strong_count() > 0);
            list.push(Arc::downgrade(&cuenta));
        }
        cuenta
    }

    fn foto(&self) -> Avance {
        Avance {
            hecho: self.hecho.load(Relaxed),
            total: self.total.load(Relaxed),
            movido: self.movido.load(Relaxed),
            n: self.n.load(Relaxed),
            archivos: self.archivos,
            conexiones: self.conexiones.load(Relaxed),
            directas: self.directas.load(Relaxed),
            nombre: self.nombre.lock().map(|n| n.clone()).unwrap_or_default(),
        }
    }

    /// Un archivo terminado. Si ha fallado, lo suyo deja de contarse en el total.
    pub fn terminado(&self, size: u64, bien: bool) {
        self.n.fetch_add(1, Relaxed);
        if !bien {
            // Su tamaño estaba en el total.
            self.total.fetch_sub(size, Relaxed);
        }
    }

    pub fn probar_directo(&self) -> bool {
        !self.sin_directo.load(Relaxed)
    }

    pub fn no_hay_directo(&self) {
        self.sin_directo.store(true, Relaxed);
    }

    pub fn directa(&self) {
        self.directas.fetch_add(1, Relaxed);
    }

    pub fn sin_comprobar(&self) {
        self.sin_comprobar.fetch_add(1, Relaxed);
    }

    pub fn cuantos_sin_comprobar(&self) -> usize {
        self.sin_comprobar.load(Relaxed)
    }

    /// Un archivo que ya estaba: cuenta como hecho sin haber movido nada.
    pub fn estaba(&self, size: u64) {
        self.hecho.fetch_add(size, Relaxed);
    }
}

/// Lo que lleva un archivo. Si se suelta sin `lista` (fallo, reintento o cancelación), sus bytes
/// se descuentan.
pub struct Parte {
    cuenta: Arc<Cuenta>,
    last: Option<u64>,
    lista: bool,
}

impl Parte {
    pub fn new(cuenta: Arc<Cuenta>, nombre: &str) -> Self {
        cuenta.conexiones.fetch_add(1, Relaxed);
        if let Ok(mut slot) = cuenta.nombre.lock() {
            nombre.clone_into(&mut slot);
        }
        Parte {
            cuenta,
            last: None,
            lista: false,
        }
    }

    /// `now`: cuánto lleva este archivo. La primera vez es lo que ya había.
    pub fn lleva(&mut self, now: u64) {
        match self.last {
            None => {
                self.cuenta.hecho.fetch_add(now, Relaxed);
            }
            Some(last) if now >= last => {
                self.cuenta.hecho.fetch_add(now - last, Relaxed);
                self.cuenta.movido.fetch_add(now - last, Relaxed);
            }
            // Se ha empezado de cero.
            Some(last) => {
                self.cuenta.hecho.fetch_sub(last - now, Relaxed);
            }
        }
        self.last = Some(now);
    }

    pub fn lista(mut self) {
        self.lista = true;
    }
}

impl Drop for Parte {
    fn drop(&mut self) {
        self.cuenta.conexiones.fetch_sub(1, Relaxed);
        if !self.lista {
            self.cuenta.hecho.fetch_sub(self.last.unwrap_or(0), Relaxed);
        }
    }
}

/// Avisa a la ventana mientras viva; al soltarlo manda la foto final.
pub struct Aviso {
    cuenta: Arc<Cuenta>,
    canal: Channel<Avance>,
    reloj: tauri::async_runtime::JoinHandle<()>,
}

impl Aviso {
    pub fn new(cuenta: Arc<Cuenta>, canal: Channel<Avance>) -> Self {
        let (of, to) = (cuenta.clone(), canal.clone());
        let reloj = tauri::async_runtime::spawn(async move {
            loop {
                let _ = to.send(of.foto());
                tokio::time::sleep(TICK).await;
            }
        });
        Aviso {
            cuenta,
            canal,
            reloj,
        }
    }
}

impl Drop for Aviso {
    fn drop(&mut self) {
        self.reloj.abort();
        let _ = self.canal.send(self.cuenta.foto());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lo_reanudado_cuenta_como_hecho_pero_no_como_movido() {
        let cuenta = Cuenta::new(2, 300);
        let mut a = Parte::new(cuenta.clone(), "a");
        a.lleva(100);
        a.lleva(150);
        a.lista();
        let f = cuenta.foto();
        assert_eq!((f.hecho, f.movido, f.conexiones), (150, 50, 0));
        // Uno que falla se descuenta.
        let mut b = Parte::new(cuenta.clone(), "b");
        b.lleva(0);
        b.lleva(40);
        drop(b);
        cuenta.terminado(150, false);
        let f = cuenta.foto();
        assert_eq!((f.hecho, f.total, f.n), (150, 150, 1));
    }
}
