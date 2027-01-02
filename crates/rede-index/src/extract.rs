//! Sacar las palabras de un archivo. El texto se lee a trozos aquí mismo; docx, odt y PDF los abre
//! un proceso hijo (este mismo binario) con límite de tiempo, memoria y salida: un archivo hecho
//! para romper el lector solo rompe al hijo.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// La orden oculta con la que el binario se llama a sí mismo.
pub const COMMAND: &str = "__extract";
/// Lo que puede medir un archivo de texto, y uno de documento.
const MAX_TEXT: u64 = 8 << 20;
const MAX_DOCUMENT: u64 = 32 << 20;
/// Texto que sale de un documento, como mucho.
const MAX_OUTPUT: u64 = 2 << 20;
/// Lo que se descomprime de un docx u odt, como mucho.
const MAX_UNZIPPED: u64 = 32 << 20;
const MAX_MEMORY: u64 = 512 << 20;
const TIMEOUT: Duration = Duration::from_secs(20);
/// Palabras distintas por documento.
const MAX_WORDS: usize = 50_000;

const TEXT: &[&str] = &[
    "bat", "c", "cc", "cfg", "conf", "cpp", "cs", "css", "csv", "go", "h", "hpp", "html", "ini",
    "java", "js", "json", "kt", "log", "lua", "md", "markdown", "org", "php", "pl", "ps1", "py",
    "r", "rb", "rs", "rst", "sh", "sql", "swift", "tex", "toml", "ts", "tsv", "txt", "xml", "yaml",
    "yml",
];

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Kind {
    Text,
    Docx,
    Odt,
    Pdf,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Text => "text",
            Kind::Docx => "docx",
            Kind::Odt => "odt",
            Kind::Pdf => "pdf",
        }
    }
}

/// ¿Se indexa un archivo así, con ese nombre y tamaño?
pub fn kind_of(rel: &str, size: u64) -> Option<Kind> {
    let (_, extension) = rel.rsplit_once('.')?;
    let extension = extension.to_ascii_lowercase();
    let (kind, max) = match extension.as_str() {
        "docx" => (Kind::Docx, MAX_DOCUMENT),
        "odt" => (Kind::Odt, MAX_DOCUMENT),
        "pdf" => (Kind::Pdf, MAX_DOCUMENT),
        e if TEXT.contains(&e) => (Kind::Text, MAX_TEXT),
        _ => return None,
    };
    (size <= max).then_some(kind)
}

/// Las palabras de un documento y cuántas veces sale cada una.
#[derive(Default)]
pub struct Words {
    pub(crate) counts: HashMap<String, u32>,
    pub(crate) total: u32,
    /// El trozo de palabra con el que acabó lo último que llegó.
    carry: Vec<u8>,
}

impl Words {
    fn add(&mut self, bytes: &[u8]) {
        for word in rede_core::text::words(&String::from_utf8_lossy(bytes)) {
            self.total = self.total.saturating_add(1);
            if let Some(count) = self.counts.get_mut(&word) {
                *count += 1;
            } else if self.counts.len() < MAX_WORDS {
                self.counts.insert(word, 1);
            }
        }
    }

    /// Un trozo del texto; puede cortar una palabra (o una letra) por la mitad.
    pub fn feed(&mut self, chunk: &[u8]) {
        self.carry.extend_from_slice(chunk);
        let cut = match self.carry.iter().rposition(u8::is_ascii_whitespace) {
            Some(at) => at + 1,
            // Sin un solo espacio en 64 KiB no hay palabra que cuidar.
            None if self.carry.len() > 64 << 10 => self.carry.len(),
            None => return,
        };
        let rest = self.carry.split_off(cut);
        let ready = std::mem::replace(&mut self.carry, rest);
        self.add(&ready);
    }

    pub fn finish(&mut self) {
        let last = std::mem::take(&mut self.carry);
        self.add(&last);
    }

    /// Lee todo lo que dé `from`. `false`: no era texto (tiene bytes nulos).
    fn read(&mut self, from: impl Read) -> io::Result<bool> {
        let mut from = BufReader::with_capacity(64 << 10, from);
        loop {
            let chunk = from.fill_buf()?;
            if chunk.is_empty() {
                self.finish();
                return Ok(true);
            }
            if chunk.contains(&0) {
                return Ok(false);
            }
            self.feed(chunk);
            let n = chunk.len();
            from.consume(n);
        }
    }
}

/// Las palabras de `file`. `extractor` es el binario que atiende `COMMAND`. Vacío: no se ha podido
/// leer, y no merece la pena reintentarlo hasta que cambie. `Err`: ni se ha intentado.
pub fn words_of(kind: Kind, file: File, extractor: &Path) -> io::Result<Words> {
    let mut words = Words::default();
    if kind == Kind::Text {
        // `take`: puede crecer mientras se lee.
        let text = words.read(file.take(MAX_TEXT))?;
        return Ok(if text { words } else { Words::default() });
    }
    run_child(kind, file, extractor, TIMEOUT)
}

fn run_child(kind: Kind, file: File, extractor: &Path, limit: Duration) -> io::Result<Words> {
    let mut child = Command::new(extractor)
        .args([COMMAND, kind.name()])
        // El archivo ya abierto, sin rutas: es exactamente el que se ha comprobado.
        .stdin(file)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + limit;
    let out = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let (done, result) = mpsc::channel();
    std::thread::spawn(move || {
        let mut words = Words::default();
        let read = words.read(out.take(MAX_OUTPUT));
        let _ = done.send(read.map(|_| words));
    });
    let words = result.recv_timeout(limit);
    // Con la salida leída (o cortada) ya solo queda que termine.
    let clean = loop {
        match child.try_wait()? {
            Some(status) => break status.success(),
            None if words.is_ok() && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    Ok(match words {
        Ok(Ok(words)) if clean || words.total > 0 => words,
        _ => Words::default(),
    })
}

const THUMB: &str = "thumb";
/// La foto más grande de la que se hace miniatura, en bytes y en puntos.
const MAX_IMAGE: u64 = 64 << 20;
const MAX_PIXELS: u64 = 64 << 20;
/// Lado mayor de la miniatura, y lo que puede ocupar.
const THUMB_SIDE: u32 = 320;
pub const MAX_THUMB: u64 = 256 << 10;

/// Miniatura JPEG de la foto abierta en `file`, hecha por el proceso hijo. `None`: no se puede
/// (formato que no se entiende, como HEIC, archivo roto o demasiado grande).
pub fn thumbnail(file: File, extractor: &Path) -> io::Result<Option<Vec<u8>>> {
    let mut child = Command::new(extractor)
        .args([COMMAND, THUMB])
        .stdin(file)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let out = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let (done, result) = mpsc::channel();
    std::thread::spawn(move || {
        let mut data = Vec::new();
        let read = out.take(MAX_THUMB + 1).read_to_end(&mut data);
        let _ = done.send(read.map(|_| data));
    });
    let data = result.recv_timeout(TIMEOUT);
    if data.is_err() {
        let _ = child.kill();
    }
    let clean = child.wait()?.success();
    Ok(match data {
        Ok(Ok(data)) if clean && data.len() as u64 <= MAX_THUMB => Some(data),
        _ => None,
    })
}

fn shrink(file: File, out: &mut impl Write) -> io::Result<()> {
    use image::{DynamicImage, ImageDecoder, ImageReader};
    if file.metadata()?.len() > MAX_IMAGE {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let reader = ImageReader::new(BufReader::new(file)).with_guessed_format()?;
    let mut decoder = reader.into_decoder().map_err(io::Error::other)?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    // Las fotos del móvil van giradas por una marca EXIF.
    let turn = decoder.orientation().map_err(io::Error::other)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(io::Error::other)?;
    image.apply_orientation(turn);
    let small = image.thumbnail(THUMB_SIDE, THUMB_SIDE).to_rgb8();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 75)
        .encode_image(&small)
        .map_err(io::Error::other)?;
    out.write_all(&jpeg)
}

/// El proceso hijo: `{COMMAND} {tipo}`, con el archivo en la entrada y el texto a la salida.
pub fn child(kind: &str) -> ExitCode {
    limit_myself();
    let done = stdin_file().and_then(|file| {
        let mut out = io::stdout().lock();
        match kind {
            "docx" => office(file, "word/document.xml", &mut out),
            "odt" => office(file, "content.xml", &mut out),
            "pdf" => pdf(file, &mut out),
            THUMB => shrink(file, &mut out),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    });
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

/// Cuánto más puede pedir este proceso; 0: sin límite (todo menos el hijo).
static CAP: AtomicIsize = AtomicIsize::new(0);
static USED: AtomicIsize = AtomicIsize::new(0);

/// El asignador del sistema, contando en el hijo: el límite que vale en todos los sistemas.
struct Capped;

#[global_allocator]
static ALLOCATOR: Capped = Capped;

fn charge(more: isize) {
    let cap = CAP.load(Ordering::Relaxed);
    if cap != 0 && USED.fetch_add(more, Ordering::Relaxed).saturating_add(more) > cap {
        std::process::abort();
    }
}

// SAFETY: todo lo hace `System`; aquí solo se cuenta.
unsafe impl GlobalAlloc for Capped {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        charge(layout.size() as isize);
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        charge(layout.size() as isize);
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        charge(-(layout.size() as isize));
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        charge(size as isize - layout.size() as isize);
        unsafe { System.realloc(ptr, layout, size) }
    }
}

// La memoria la limita `Capped` en todos; `RLIMIT_AS` cubre además lo que no pase por él.
fn limit_myself() {
    CAP.store(MAX_MEMORY as isize, Ordering::Relaxed);
    #[cfg(unix)]
    // SAFETY: `setrlimit` solo lee la estructura que se le pasa.
    unsafe {
        let memory = libc::rlimit {
            rlim_cur: MAX_MEMORY as libc::rlim_t,
            rlim_max: MAX_MEMORY as libc::rlim_t,
        };
        libc::setrlimit(libc::RLIMIT_AS, &memory);
        // Por si quien llama se muere y nadie lo para.
        let seconds = TIMEOUT.as_secs() as libc::rlim_t;
        let cpu = libc::rlimit {
            rlim_cur: seconds,
            rlim_max: seconds,
        };
        libc::setrlimit(libc::RLIMIT_CPU, &cpu);
    }
}

/// La entrada como archivo: un zip necesita saltar por él.
fn stdin_file() -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        Ok(io::stdin().as_fd().try_clone_to_owned()?.into())
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        Ok(io::stdin().as_handle().try_clone_to_owned()?.into())
    }
}

/// El texto de un docx u odt: una entrada XML del zip.
fn office(file: File, entry: &str, out: &mut impl Write) -> io::Result<()> {
    use quick_xml::events::Event;
    let mut zip = zip::ZipArchive::new(file).map_err(io::Error::other)?;
    let entry = zip.by_name(entry).map_err(io::Error::other)?;
    // El tope es sobre lo descomprimido de verdad, diga lo que diga la cabecera del zip.
    let mut xml = quick_xml::Reader::from_reader(BufReader::new(entry.take(MAX_UNZIPPED)));
    let mut buf = Vec::new();
    let mut left = MAX_OUTPUT as usize;
    let mut put = |text: &str| {
        let mut n = text.len().min(left);
        while !text.is_char_boundary(n) {
            n -= 1;
        }
        left -= n;
        out.write_all(&text.as_bytes()[..n])?;
        Ok::<_, io::Error>(left >= 4)
    };
    loop {
        let more = match xml.read_event_into(&mut buf).map_err(io::Error::other)? {
            Event::Eof => break,
            Event::Text(text) => put(&text)?,
            Event::GeneralRef(entity) => match entity.resolve_char_ref() {
                Ok(Some(c)) => put(c.encode_utf8(&mut [0; 4]))?,
                _ => put(" ")?,
            },
            // Párrafos, títulos, saltos y tabuladores separan palabras; los tramos de formato, no.
            Event::End(e) if matches!(e.local_name().as_ref(), "p" | "h") => put(" ")?,
            Event::Empty(e) if matches!(e.local_name().as_ref(), "br" | "tab" | "s") => put(" ")?,
            _ => true,
        };
        if !more {
            break;
        }
        buf.clear();
    }
    out.flush()
}

fn pdf(file: File, out: &mut impl Write) -> io::Result<()> {
    let mut bytes = Vec::new();
    file.take(MAX_DOCUMENT).read_to_end(&mut bytes)?;
    let text = pdf_extract::extract_text_from_mem(&bytes).map_err(io::Error::other)?;
    let bytes = text.as_bytes();
    out.write_all(&bytes[..bytes.len().min(MAX_OUTPUT as usize)])?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_miniatura_es_pequena_y_lo_roto_se_rechaza() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("foto.png");
        image::RgbImage::new(1000, 500).save(&path).unwrap();
        let mut out = Vec::new();
        shrink(File::open(&path).unwrap(), &mut out).unwrap();
        let small = image::load_from_memory(&out).unwrap();
        assert_eq!((small.width(), small.height()), (320, 160));
        std::fs::write(&path, b"no es una foto").unwrap();
        assert!(shrink(File::open(&path).unwrap(), &mut Vec::new()).is_err());
    }
    use std::io::{Seek, SeekFrom};
    use zip::write::SimpleFileOptions;

    #[test]
    fn que_se_indexa() {
        assert_eq!(kind_of("a/Notas.TXT", 10), Some(Kind::Text));
        assert_eq!(kind_of("a.pdf", MAX_DOCUMENT), Some(Kind::Pdf));
        assert_eq!(kind_of("a.txt", MAX_TEXT + 1), None);
        assert_eq!(kind_of("a.mp4", 1), None);
        assert_eq!(kind_of("sin", 1), None);
    }

    #[test]
    fn las_palabras_cortadas_entre_trozos_no_se_parten() {
        let text = "árbol canción ".repeat(10);
        let mut words = Words::default();
        for chunk in text.as_bytes().chunks(3) {
            words.feed(chunk);
        }
        words.finish();
        assert_eq!((words.counts["arbol"], words.counts["cancion"]), (10, 10));
        assert!(!Words::default().read(&b"a\0b"[..]).unwrap());
    }

    fn docx(body: impl FnOnce(&mut dyn Write)) -> File {
        let mut zip = zip::ZipWriter::new(tempfile::tempfile().unwrap());
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("word/document.xml", options).unwrap();
        body(&mut zip);
        let mut file = zip.finish().unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file
    }

    #[test]
    fn un_docx_y_una_bomba_zip() {
        let file = docx(|out| {
            let xml = "<w:d><w:p><w:t>Hel</w:t><w:t>lo &#241;u</w:t></w:p><w:p><w:t>fin</w:t></w:p></w:d>";
            out.write_all(xml.as_bytes()).unwrap();
        });
        let mut out = Vec::new();
        office(file, "word/document.xml", &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "Hello ñu fin ");
        // 200 MB que comprimidos no llegan a 1: sale como mucho el tope.
        let bomb = docx(|out| {
            out.write_all(b"<w:d>").unwrap();
            let paragraph = "<w:p><w:t>bomba</w:t></w:p>".repeat(1000);
            for _ in 0..7000 {
                out.write_all(paragraph.as_bytes()).unwrap();
            }
        });
        assert!(bomb.metadata().unwrap().len() < 2 << 20);
        let mut out = Vec::new();
        // Puede acabar en error (XML cortado) o al llenar la salida; lo que no puede es pasarse.
        let _ = office(bomb, "word/document.xml", &mut out);
        assert!(out.len() as u64 <= MAX_OUTPUT && out.starts_with(b"bomba"));
    }

    #[test]
    fn pasarse_de_memoria_aborta() {
        // El límite es de todo el proceso: se prueba en otro.
        if std::env::var_os("REDE_TEST_CAP").is_some() {
            CAP.store(MAX_MEMORY as isize, Ordering::Relaxed);
            std::hint::black_box(Vec::<u8>::with_capacity(MAX_MEMORY as usize + 1));
            return;
        }
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "extract::tests::pasarse_de_memoria_aborta"])
            .env("REDE_TEST_CAP", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success());
    }

    #[cfg(unix)]
    #[test]
    fn un_hijo_que_se_cuelga_se_mata() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let script = t.path().join("cuelga");
        std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();
        let file = tempfile::tempfile().unwrap();
        let words = run_child(Kind::Pdf, file, &script, Duration::from_millis(300)).unwrap();
        assert_eq!(words.total, 0);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
