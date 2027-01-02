//! Tablón de textos y enlaces entre equipos: lo ve quien tenga sesión en el hub.
// shortcut: solo en memoria (se pierde al reiniciar el hub); guardarlo en disco si molesta.

use super::{Shared, no_store, now};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rede_core::protocol::{Note, SEND_HEADER};
use std::collections::VecDeque;

const MAX_NOTES: usize = 50;
pub(crate) const MAX_NOTE: usize = 16 << 10;
const NOTE_LIFE: u64 = 24 * 3600;

#[derive(Default)]
pub(crate) struct Board {
    notes: VecDeque<Note>,
    last: u64,
}

impl Board {
    fn expire(&mut self, t: u64) {
        self.notes.retain(|n| n.at + NOTE_LIFE > t);
    }

    fn add(&mut self, text: String, t: u64) {
        self.expire(t);
        self.last += 1;
        self.notes.push_front(Note {
            id: self.last,
            text,
            at: t,
        });
        self.notes.truncate(MAX_NOTES);
    }
}

pub(crate) async fn list(State(state): State<Shared>) -> Response {
    let mut hub = state.lock().await;
    hub.board.expire(now());
    no_store(Json(hub.board.notes.clone()))
}

pub(crate) async fn add(State(state): State<Shared>, headers: HeaderMap, text: String) -> Response {
    // Un formulario de otra web no puede poner cabeceras propias.
    if !headers.contains_key(SEND_HEADER) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if text.trim().is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    state.lock().await.board.add(text, now());
    StatusCode::CREATED.into_response()
}

pub(crate) async fn remove(
    State(state): State<Shared>,
    Path(id): Path<u64>,
    headers: HeaderMap,
) -> Response {
    if !headers.contains_key(SEND_HEADER) {
        return StatusCode::FORBIDDEN.into_response();
    }
    state.lock().await.board.notes.retain(|n| n.id != id);
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_tablon_tiene_tope_y_caduca() {
        let mut board = Board::default();
        for i in 0..MAX_NOTES + 5 {
            board.add(i.to_string(), 100);
        }
        assert_eq!(board.notes.len(), MAX_NOTES);
        assert_eq!(board.notes[0].text, (MAX_NOTES + 4).to_string());
        board.expire(100 + NOTE_LIFE);
        assert!(board.notes.is_empty());
    }
}
