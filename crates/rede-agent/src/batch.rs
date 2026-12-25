//! Varias transferencias a la vez, sin pasar de un tope.

use std::collections::VecDeque;
use std::io::{self, ErrorKind};
use std::time::Duration;
use tokio::task::JoinSet;

/// Esperas cuando no queda ninguna en marcha y el otro lado sigue diciendo que está ocupado.
pub const WAITS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(4),
    Duration::from_secs(15),
];

/// Ejecuta `work` con cada elemento, `width` a la vez como mucho, y va contando cada resultado a
/// `done`. Si contestan «ocupado» o «apagado», el elemento vuelve a la cola y se baja el ancho (así
/// vale con hubs y agentes que admiten menos). Se para del todo sin sesión, o si tras esperar
/// sigue igual. Devuelve cuántos no han llegado a terminar.
///
/// Abortar la tarea que espera aquí aborta también las transferencias en marcha.
pub async fn run<T, F, Fut>(
    items: Vec<T>,
    width: usize,
    waits: &[Duration],
    work: F,
    mut done: impl FnMut(T, io::Result<bool>),
) -> usize
where
    T: Clone + Send + 'static,
    F: Fn(T) -> Fut,
    Fut: Future<Output = io::Result<bool>> + Send + 'static,
{
    let mut queue: VecDeque<T> = items.into();
    let mut width = width.max(1);
    let mut left = waits.iter();
    let mut running = JoinSet::new();
    let mut lost = 0;
    loop {
        while running.len() < width
            && let Some(item) = queue.pop_front()
        {
            let task = work(item.clone());
            running.spawn(async move { (item, task.await) });
        }
        let Some(joined) = running.join_next().await else {
            break;
        };
        let Ok((item, result)) = joined else {
            lost += 1;
            continue;
        };
        match result {
            Err(e) if matches!(e.kind(), ErrorKind::NotConnected | ErrorKind::ResourceBusy) => {
                if !running.is_empty() {
                    width = running.len();
                    queue.push_front(item);
                } else if let Some(wait) = left.next() {
                    tokio::time::sleep(*wait).await;
                    queue.push_front(item);
                } else {
                    done(item, Err(e));
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                done(item, Err(e));
                break;
            }
            result => {
                left = waits.iter();
                done(item, result);
            }
        }
    }
    // Las que seguían en marcha al parar se abortan al soltar `running`.
    queue.len() + running.len() + lost
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn block_on<T>(f: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn respeta_el_ancho_y_lo_baja_si_hay_ocupado() {
        block_on(async {
            let now = Arc::new(AtomicUsize::new(0));
            let top = Arc::new(AtomicUsize::new(0));
            let mut finished = Vec::new();
            // El otro lado solo admite dos a la vez.
            let left = run(
                (0..20).collect(),
                3,
                &[Duration::from_millis(1)],
                |i: u32| {
                    let (now, top) = (now.clone(), top.clone());
                    async move {
                        let n = now.fetch_add(1, Ordering::SeqCst) + 1;
                        top.fetch_max(n, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(2)).await;
                        now.fetch_sub(1, Ordering::SeqCst);
                        if n > 2 {
                            return Err(io::Error::from(ErrorKind::ResourceBusy));
                        }
                        Ok(i.is_multiple_of(2))
                    }
                },
                |i, r| finished.push((i, r.unwrap())),
            )
            .await;
            finished.sort();
            assert_eq!(left, 0);
            assert_eq!(finished.len(), 20);
            assert!(top.load(Ordering::SeqCst) <= 3);
        });
    }

    #[test]
    fn al_parar_cuenta_tambien_las_que_iban_a_medias() {
        block_on(async {
            let mut failed = 0;
            let left = run(
                vec![0, 1, 2, 3],
                3,
                &WAITS,
                |i| async move {
                    if i > 0 {
                        std::future::pending::<()>().await;
                    }
                    Err(io::Error::from(ErrorKind::PermissionDenied))
                },
                |_, _| failed += 1,
            )
            .await;
            assert_eq!((left, failed), (3, 1));
        });
    }

    #[test]
    fn se_para_si_el_equipo_sigue_apagado_o_no_hay_sesion() {
        block_on(async {
            for (kind, tries) in [
                (ErrorKind::NotConnected, 3),
                (ErrorKind::PermissionDenied, 1),
            ] {
                let calls = Arc::new(AtomicUsize::new(0));
                let mut failed = 0;
                let left = run(
                    vec![1, 2, 3],
                    1,
                    &[Duration::ZERO, Duration::ZERO],
                    |_| {
                        calls.fetch_add(1, Ordering::SeqCst);
                        async move { Err(io::Error::from(kind)) }
                    },
                    |_, _| failed += 1,
                )
                .await;
                assert_eq!((left, failed, calls.load(Ordering::SeqCst)), (2, 1, tries));
            }
        });
    }
}
