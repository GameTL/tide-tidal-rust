//! Sealed audio files: ChaCha20 under a key that never leaves this computer.
//!
//! A sealed file is `MAGIC ‖ key id ‖ nonce ‖ ciphertext`. ChaCha20 is a stream cipher,
//! so a sealed file can be appended to while it is being read, and any
//! position can be decrypted without reading what comes before it.
//!
//! This keeps the files useless to anyone holding only the drive they are on.
//! It is not DRM: whoever controls the computer that has the key can still get
//! at the audio.

use chacha20::ChaCha20;
use chacha20::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::OnceLock;

const MAGIC: &[u8; 8] = b"TIDEENC1";
const ID_LEN: usize = 8;
const NONCE_LEN: usize = 12;
/// Bytes in front of the audio.
pub const HEADER_LEN: u64 = (MAGIC.len() + ID_LEN + NONCE_LEN) as u64;

pub type Key = [u8; 32];

static KEY: OnceLock<Key> = OnceLock::new();

/// Install the key kept for this computer. Only the first key counts.
pub fn set_key(key: Key) {
    let _ = KEY.set(key);
}

/// The installed key, or a throwaway one: nothing is ever written in the clear,
/// and what was written without a stored key is unreadable after a restart.
fn key() -> &'static Key {
    KEY.get_or_init(random)
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).expect("the system has no random numbers");
    bytes
}

fn cipher(nonce: &[u8; NONCE_LEN], at: u64) -> ChaCha20 {
    let mut cipher = ChaCha20::new(key().into(), nonce.into());
    cipher.seek(at);
    cipher
}

/// Tells one key's files from another's without saying anything about the key.
fn key_id() -> [u8; ID_LEN] {
    let mut id = [0u8; ID_LEN];
    // A nonce no file uses: theirs are random.
    cipher(&[0; NONCE_LEN], 0).apply_keystream(&mut id);
    id
}

/// Nonce and key id of a sealed file, `None` for a plain one.
fn read_header(file: &mut File) -> io::Result<Option<([u8; NONCE_LEN], [u8; ID_LEN])>> {
    let mut header = [0u8; HEADER_LEN as usize];
    file.seek(SeekFrom::Start(0))?;
    let sealed = match file.read_exact(&mut header) {
        Ok(()) => header.starts_with(MAGIC),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => false,
        Err(e) => return Err(e),
    };
    if !sealed {
        file.seek(SeekFrom::Start(0))?;
        return Ok(None);
    }
    let mut id = [0u8; ID_LEN];
    id.copy_from_slice(&header[MAGIC.len()..MAGIC.len() + ID_LEN]);
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(&header[MAGIC.len() + ID_LEN..]);
    Ok(Some((nonce, id)))
}

/// The nonce of a sealed file made with this key.
fn own_nonce(file: &mut File) -> io::Result<Option<[u8; NONCE_LEN]>> {
    match read_header(file)? {
        Some((_, id)) if id != key_id() => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "sealed on another computer",
        )),
        header => Ok(header.map(|(nonce, _)| nonce)),
    }
}

/// Encrypted bytes are written in pieces of this size.
const CHUNK: usize = 64 * 1024;

fn seal_onto(file: &mut File, nonce: &[u8; NONCE_LEN], at: u64, bytes: &[u8]) -> io::Result<()> {
    let mut cipher = cipher(nonce, at);
    let mut buf = vec![0u8; CHUNK.min(bytes.len())];
    for chunk in bytes.chunks(CHUNK) {
        let out = &mut buf[..chunk.len()];
        out.copy_from_slice(chunk);
        cipher.apply_keystream(out);
        file.write_all(out)?;
    }
    Ok(())
}

/// A sealed file being written from the start.
pub struct Writer {
    file: File,
    nonce: [u8; NONCE_LEN],
    len: u64,
}

impl Writer {
    pub fn create(path: &Path) -> io::Result<Self> {
        let mut file = File::create(path)?;
        let nonce = random();
        file.write_all(MAGIC)?;
        file.write_all(&key_id())?;
        file.write_all(&nonce)?;
        Ok(Self {
            file,
            nonce,
            len: 0,
        })
    }

    /// Continue a sealed file where it ends.
    pub fn append_to(path: &Path) -> io::Result<Self> {
        let mut file = File::options().read(true).write(true).open(path)?;
        let nonce = own_nonce(&mut file)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "not a sealed file"))?;
        let len = file.seek(SeekFrom::End(0))? - HEADER_LEN;
        Ok(Self { file, nonce, len })
    }

    pub fn push(&mut self, bytes: &[u8]) -> io::Result<()> {
        seal_onto(&mut self.file, &self.nonce, self.len, bytes)?;
        self.len += bytes.len() as u64;
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<()> {
        self.file.flush()
    }

    /// Finish and wait until the drive really has it.
    pub fn finish_synced(mut self) -> io::Result<()> {
        self.file.flush()?;
        self.file.sync_all()
    }
}

/// Seal `bytes` into a new file at `path`.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut writer = Writer::create(path)?;
    writer.push(bytes)?;
    writer.finish()
}

/// Everything in a sealed (or plain) file.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    Reader::open(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Whether this computer can play the file: its own sealed files, or plain ones.
pub fn is_readable(path: &Path) -> bool {
    File::open(path).and_then(|mut f| own_nonce(&mut f)).is_ok()
}

pub fn is_sealed(path: &Path) -> bool {
    File::open(path)
        .and_then(|mut f| read_header(&mut f))
        .is_ok_and(|nonce| nonce.is_some())
}

/// Seal a plain file where it lies: written next to it, then renamed over it,
/// so an interrupted run leaves the original whole.
pub fn seal_in_place(path: &Path) -> io::Result<()> {
    if is_sealed(path) {
        return Ok(());
    }
    let staged = path.with_extension("sealing");
    let result = (|| {
        let mut plain = File::open(path)?;
        let mut writer = Writer::create(&staged)?;
        let mut buf = vec![0u8; CHUNK];
        loop {
            match plain.read(&mut buf)? {
                0 => break,
                n => writer.push(&buf[..n])?,
            }
        }
        writer.file.sync_all()?;
        std::fs::rename(&staged, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    result
}

/// Reads a sealed file as the plain bytes it holds; a plain file passes through.
pub struct Reader {
    file: File,
    nonce: Option<[u8; NONCE_LEN]>,
    /// Position within the audio.
    pos: u64,
}

impl Reader {
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let nonce = own_nonce(&mut file)?;
        Ok(Self {
            file,
            nonce,
            pos: 0,
        })
    }

    fn header(&self) -> u64 {
        if self.nonce.is_some() { HEADER_LEN } else { 0 }
    }

    /// Bytes of audio currently in the file (it may still be growing).
    pub fn byte_len(&self) -> Option<u64> {
        let len = self.file.metadata().ok()?.len();
        Some(len.saturating_sub(self.header()))
    }
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        if let Some(nonce) = &self.nonce {
            cipher(nonce, self.pos).apply_keystream(&mut buf[..n]);
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Reader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let header = self.header();
        let pos = match to {
            SeekFrom::Start(n) => n.checked_add(header),
            SeekFrom::Current(n) => (self.pos + header).checked_add_signed(n),
            SeekFrom::End(n) => self.file.metadata()?.len().checked_add_signed(n),
        }
        .filter(|&at| at >= header)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        self.file.seek(SeekFrom::Start(pos))?;
        self.pos = pos - header;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("tide_vault_{name}_{}", std::process::id()))
    }

    fn audio() -> Vec<u8> {
        (0..200_000u32).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn sealed_bytes_are_not_the_audio_and_read_back_from_any_position() {
        let path = temp("seek");
        let plain = audio();
        write(&path, &plain).unwrap();

        let raw = std::fs::read(&path).unwrap();
        assert_eq!(raw.len() as u64, HEADER_LEN + plain.len() as u64);
        assert!(!raw.windows(64).any(|w| w == &plain[..64]));

        let mut reader = Reader::open(&path).unwrap();
        assert_eq!(reader.byte_len(), Some(plain.len() as u64));
        for at in [0usize, 1, 63, 64, 65_537, 199_000] {
            reader.seek(SeekFrom::Start(at as u64)).unwrap();
            let mut got = vec![0u8; 100];
            reader.read_exact(&mut got).unwrap();
            assert_eq!(got, plain[at..at + 100], "from {at}");
        }
        reader.seek(SeekFrom::End(-4)).unwrap();
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, plain[plain.len() - 4..]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_file_from_another_key_is_refused() {
        let path = temp("foreign");
        write(&path, b"audio").unwrap();
        let mut raw = std::fs::read(&path).unwrap();
        raw[MAGIC.len()] ^= 1;
        std::fs::write(&path, raw).unwrap();
        assert!(is_sealed(&path));
        assert!(!is_readable(&path));
        assert!(Reader::open(&path).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_reader_follows_a_file_that_grows() {
        let path = temp("grow");
        let plain = audio();
        write(&path, &plain[..1000]).unwrap();
        let mut reader = Reader::open(&path).unwrap();
        let mut got = Vec::new();
        reader.read_to_end(&mut got).unwrap();

        let mut writer = Writer::append_to(&path).unwrap();
        writer.push(&plain[1000..]).unwrap();
        writer.finish().unwrap();

        reader.read_to_end(&mut got).unwrap();
        assert_eq!(got, plain);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_plain_file_passes_through_until_it_is_sealed() {
        let path = temp("migrate");
        let plain = audio();
        std::fs::write(&path, &plain).unwrap();
        assert!(!is_sealed(&path));
        assert_eq!(read(&path).unwrap(), plain);

        seal_in_place(&path).unwrap();
        assert!(is_sealed(&path));
        assert_ne!(
            std::fs::read(&path).unwrap()[HEADER_LEN as usize..],
            plain[..]
        );
        assert_eq!(read(&path).unwrap(), plain);
        // Sealing again must not encrypt twice.
        seal_in_place(&path).unwrap();
        assert_eq!(read(&path).unwrap(), plain);
        std::fs::remove_file(path).unwrap();
    }
}
