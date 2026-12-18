//! Emparejar con el código sin enviarlo (PAKE: SPAKE2). Los dos lados demuestran que conocen el
//! código y que ven la MISMA clave TLS del hub; un impostor o alguien en medio no puede, y con lo
//! que ve pasar por la red no puede probar códigos a solas: solo le queda adivinar en directo.

use crate::auth::{same, sha256};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};

/// Los mensajes de `/api/pair`, en este orden. `Error` lleva un número de estado HTTP.
#[derive(Serialize, Deserialize, Debug)]
pub enum Msg {
    Start { name: String, spake: Vec<u8> },
    Reply { spake: Vec<u8>, proof: [u8; 32] },
    Confirm { proof: [u8; 32], password: String },
    Done { token: String },
    Error { status: u16 },
}

/// "k7qm 3xpa" y "K7QM-3XPA" son el mismo código.
pub fn normalize(code: &str) -> String {
    code.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// El secreto compartido: justo lo que el hub guarda del código.
pub fn secret(code: &str) -> [u8; 32] {
    sha256(&normalize(code))
}

pub struct Pake(Spake2<Ed25519Group>);

/// La clave que sale de la conversación. Solo coincide si todo coincidía.
pub struct Key(Vec<u8>);

fn identities(name: &str, pin: &[u8; 32]) -> (Identity, Identity) {
    let mut hub = b"rede-pair-v1 hub ".to_vec();
    hub.extend_from_slice(pin);
    (
        Identity::new(format!("rede-pair-v1 agent {name}").as_bytes()),
        Identity::new(&hub),
    )
}

/// Lado del equipo que se une. `pin` es la huella que está viendo.
pub fn start_agent(secret: &[u8; 32], name: &str, pin: &[u8; 32]) -> (Pake, Vec<u8>) {
    let (a, b) = identities(name, pin);
    let (state, msg) = Spake2::<Ed25519Group>::start_a(&Password::new(secret), &a, &b);
    (Pake(state), msg)
}

/// Lado del hub. `pin` es la huella de su propia clave.
pub fn start_hub(secret: &[u8; 32], name: &str, pin: &[u8; 32]) -> (Pake, Vec<u8>) {
    let (a, b) = identities(name, pin);
    let (state, msg) = Spake2::<Ed25519Group>::start_b(&Password::new(secret), &a, &b);
    (Pake(state), msg)
}

impl Pake {
    pub fn finish(self, other: &[u8]) -> Option<Key> {
        self.0.finish(other).ok().map(Key)
    }
}

impl Key {
    fn proof(&self, who: &str) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(who);
        h.update(&self.0);
        h.finalize().into()
    }

    pub fn hub_proof(&self) -> [u8; 32] {
        self.proof("hub")
    }

    pub fn agent_proof(&self) -> [u8; 32] {
        self.proof("agent")
    }

    pub fn check_hub(&self, proof: &[u8]) -> bool {
        same(&self.hub_proof(), proof)
    }

    pub fn check_agent(&self, proof: &[u8]) -> bool {
        same(&self.agent_proof(), proof)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(code_a: &str, code_h: &str, pin_a: u8, pin_h: u8) -> (Key, Key) {
        let (a, msg_a) = start_agent(&secret(code_a), "pc", &[pin_a; 32]);
        let (h, msg_h) = start_hub(&secret(code_h), "pc", &[pin_h; 32]);
        (a.finish(&msg_h).unwrap(), h.finish(&msg_a).unwrap())
    }

    #[test]
    fn solo_coincide_con_el_mismo_codigo_y_la_misma_clave_del_hub() {
        let (a, h) = keys("k7qm 3xpa", "K7QM-3XPA", 1, 1);
        assert!(a.check_hub(&h.hub_proof()) && h.check_agent(&a.agent_proof()));
        // La prueba del hub no sirve como prueba del equipo, ni al revés.
        assert!(!h.check_agent(&h.hub_proof()));
        for (a, h) in [keys("AAAA", "BBBB", 1, 1), keys("AAAA", "AAAA", 1, 2)] {
            assert!(!a.check_hub(&h.hub_proof()) && !h.check_agent(&a.agent_proof()));
        }
    }
}
