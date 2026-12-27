//! The key that seals saved audio. It stays on this computer (the Keychain on
//! macOS), so a drive carrying the files cannot play them anywhere else.

use tide_vault::Key;

/// Load this computer's key, making one the first time, and install it.
/// An error means nothing should be saved: it could not be opened later.
pub fn install() -> Result<(), String> {
    tide_vault::set_key(load_or_create()?);
    Ok(())
}

fn hex(key: &Key) -> String {
    key.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse(text: &str) -> Option<Key> {
    let text = text.trim();
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let mut key = Key::default();
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(key)
}

/// `security` rather than the Keychain API: the item then belongs to a tool
/// whose signature never changes, so an updated (ad-hoc signed) TIDE does not
/// prompt for the login password.
#[cfg(target_os = "macos")]
fn load_or_create() -> Result<Key, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    const SERVICE: &str = "io.github.GameTL.tide.audio-key";
    const ACCOUNT: &str = "tide";
    const TOOL: &str = "/usr/bin/security";
    /// `errSecItemNotFound` as `security` reports it.
    const NOT_FOUND: i32 = 44;

    let find = || {
        Command::new(TOOL)
            .args(["find-generic-password", "-s", SERVICE, "-a", ACCOUNT, "-w"])
            .output()
            .map_err(|e| format!("could not run {TOOL}: {e}"))
    };
    let found = find()?;
    if found.status.success() {
        return parse(&String::from_utf8_lossy(&found.stdout))
            .ok_or_else(|| "the audio key in the Keychain is damaged".into());
    }
    // Any other failure (locked, refused) must not replace an existing key.
    if found.status.code() != Some(NOT_FOUND) {
        return Err("the Keychain did not give up the audio key".into());
    }
    let key: Key = tide_vault::random();
    // Through stdin, so the key never shows in a process list.
    let mut add = Command::new(TOOL)
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not run {TOOL}: {e}"))?;
    add.stdin
        .take()
        .ok_or("no pipe to the Keychain tool")?
        .write_all(
            format!(
                "add-generic-password -s {SERVICE} -a {ACCOUNT} -w {}\n",
                hex(&key)
            )
            .as_bytes(),
        )
        .map_err(|e| e.to_string())?;
    add.wait().map_err(|e| e.to_string())?;
    let stored = find()?;
    parse(&String::from_utf8_lossy(&stored.stdout))
        .filter(|stored| *stored == key)
        .ok_or_else(|| "the audio key could not be saved in the Keychain".into())
}

/// Elsewhere the key is a file only its owner can read.
#[cfg(not(target_os = "macos"))]
fn load_or_create() -> Result<Key, String> {
    let dir = dirs::data_dir().ok_or("no data folder")?.join("tidal-rust");
    let path = dir.join("audio.key");
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text).ok_or_else(|| "the audio key file is damaged".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key: Key = tide_vault::random();
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            std::fs::write(&path, hex(&key)).map_err(|e| e.to_string())?;
            tide_api::restrict_to_owner(&path);
            Ok(key)
        }
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_survives_the_trip_through_text() {
        let key: Key = tide_vault::random();
        assert_eq!(parse(&format!("{}\n", hex(&key))), Some(key));
        assert_eq!(parse("abc"), None);
        assert_eq!(parse(&"é".repeat(32)), None);
    }
}
