---
name: fase
description: Implementa una fase del plan de Rede de principio a fin (Opus planifica, Sonnet programa, tests, explicación). Uso /fase N.
disable-model-invocation: true
---

Implementa la fase $ARGUMENTS de `docs/PLAN.md`.

1. Lee `docs/PLAN.md` y comprueba que las fases anteriores están marcadas.
2. Planifica con `Agent` (`subagent_type: "Plan"`, `model: "opus"`). Búsquedas simples con `Explore` y `model: "haiku"`.
3. Programa con Sonnet, incluidos los tests.
4. Deja en verde `cargo test`, `cargo clippy --all-targets -- -D warnings` y `cargo fmt --check`.
5. Si la fase toca rutas, red, auth o descargas, pasa el subagente `security-reviewer` y arregla lo que encuentre.
6. Ejecuta tú la prueba de la fase de verdad, no solo los tests.
7. Marca la fase en `docs/PLAN.md`.
8. Explica al usuario en español qué se ha hecho, los conceptos nuevos y los comandos para verlo funcionar él mismo. No hagas commit sin que lo pida.
