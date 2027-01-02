//! Cómo se compara texto al buscar: lo usan la app (nombres), el índice y el hub (contenido).

/// Palabras de una consulta que se tienen en cuenta.
pub const MAX_TERMS: usize = 8;
/// Bytes de una consulta.
pub const MAX_QUERY: usize = 256;
/// Resultados de cada equipo, y de la búsqueda entera.
pub const MAX_HITS: usize = 50;

/// Puntuación TF-IDF: la misma en cada equipo y en el hub (que la rehace con las cifras de todos).
pub fn score(tf: &[u32], len: u32, docs: u64, df: &[u64]) -> f64 {
    let sum: f64 = tf
        .iter()
        .zip(df)
        .filter(|(tf, df)| **tf > 0 && **df > 0)
        .map(|(&tf, &df)| (1.0 + f64::from(tf).ln()) * (1.0 + docs as f64 / df as f64).ln())
        .sum();
    sum / f64::from(len.max(1)).sqrt()
}

/// Sin mayúsculas ni tildes, y da igual cómo estén escritas (macOS guarda los nombres
/// descompuestos, NFD).
// shortcut: solo letras latinas; las demás escrituras se comparan tal cual.
pub fn fold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .map(|c| match c {
            'á' | 'à' | 'ä' | 'â' | 'ã' | 'å' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            'ñ' => 'n',
            'ç' => 'c',
            c => c,
        })
        .collect()
}

/// Las palabras de un texto, ya plegadas: letras y números, de 2 a 40 caracteres.
pub fn words(text: &str) -> impl Iterator<Item = String> {
    // Se pliega antes de partir: en NFD la tilde va suelta y no es una letra.
    let folded = fold(text);
    let words: Vec<String> = folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| (2..=40).contains(&w.chars().count()))
        .map(str::to_owned)
        .collect();
    words.into_iter()
}

/// Las palabras distintas de una consulta, como mucho `MAX_TERMS`. Vacío si es demasiado larga.
pub fn terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    if query.len() <= MAX_QUERY {
        for word in words(query) {
            if terms.len() < MAX_TERMS && !terms.contains(&word) {
                terms.push(word);
            }
        }
    }
    terms
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tildes_nfd_y_topes() {
        assert_eq!(terms("Canción CANCIO\u{301}N, año a"), ["cancion", "ano"]);
        assert_eq!(terms("a1 b2 c3 d4 e5 f6 g7 h8 i9").len(), MAX_TERMS);
        assert!(terms(&"x ".repeat(200)).is_empty());
    }
}
