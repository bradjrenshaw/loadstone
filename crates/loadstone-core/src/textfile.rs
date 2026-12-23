//! Reading and writing the text files that edit-ini (SPEC 9.12) and
//! edit-xml (SPEC 9.14) change, so that every byte the step does not edit
//! comes back as it was: a byte-order mark, UTF-16 with a byte-order mark,
//! and a file that isn't UTF-8 (kept byte for byte).

use std::path::Path;

use anyhow::{bail, Context as _, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    /// Not valid UTF-8: read byte-per-char so it round-trips unchanged.
    Latin1,
    /// UTF-16 with a byte-order mark, as Windows programs often write.
    Utf16Le,
    Utf16Be,
}

/// A text file's content, with what it takes to write it back the same way.
pub struct TextFile {
    pub bom: bool,
    pub encoding: Encoding,
    pub text: String,
}

impl TextFile {
    /// An empty UTF-8 file without a byte-order mark.
    pub fn empty() -> TextFile {
        TextFile {
            bom: false,
            encoding: Encoding::Utf8,
            text: String::new(),
        }
    }

    pub fn read(file: &Path) -> Result<TextFile> {
        let bytes =
            std::fs::read(file).with_context(|| format!("failed to read {}", file.display()))?;
        TextFile::decode(&bytes, file)
    }

    pub fn decode(bytes: &[u8], file: &Path) -> Result<TextFile> {
        let utf16 = |body: &[u8], from: fn([u8; 2]) -> u16| -> Result<String> {
            let (pairs, odd) = body.as_chunks::<2>();
            if !odd.is_empty() {
                bail!(
                    "{} starts with a UTF-16 byte-order mark but has an odd length",
                    file.display()
                );
            }
            let units: Vec<u16> = pairs.iter().map(|&pair| from(pair)).collect();
            String::from_utf16(&units)
                .with_context(|| format!("{} is not valid UTF-16", file.display()))
        };
        if let Some(body) = bytes.strip_prefix(&[0xFF, 0xFE]) {
            return Ok(TextFile {
                bom: true,
                encoding: Encoding::Utf16Le,
                text: utf16(body, u16::from_le_bytes)?,
            });
        }
        if let Some(body) = bytes.strip_prefix(&[0xFE, 0xFF]) {
            return Ok(TextFile {
                bom: true,
                encoding: Encoding::Utf16Be,
                text: utf16(body, u16::from_be_bytes)?,
            });
        }
        let (bom, body) = match bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
            Some(rest) => (true, rest),
            None => (false, bytes),
        };
        // Text files hold no NUL bytes; these are almost surely UTF-16
        // without a byte-order mark, which can't be edited safely.
        if body.contains(&0) {
            bail!(
                "{} looks like UTF-16 text without a byte-order mark; refusing to edit it",
                file.display()
            );
        }
        Ok(match std::str::from_utf8(body) {
            Ok(t) => TextFile {
                bom,
                encoding: Encoding::Utf8,
                text: t.to_string(),
            },
            Err(_) => TextFile {
                bom,
                encoding: Encoding::Latin1,
                text: body.iter().map(|&b| b as char).collect(),
            },
        })
    }

    /// The file's bytes: `text` in the encoding, and with the byte-order
    /// mark, it was read with.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let text = &self.text;
        let mut out = Vec::with_capacity(text.len() + 3);
        match self.encoding {
            Encoding::Utf8 | Encoding::Latin1 if self.bom => {
                out.extend_from_slice(&[0xEF, 0xBB, 0xBF])
            }
            _ => {}
        }
        match self.encoding {
            Encoding::Utf8 => out.extend_from_slice(text.as_bytes()),
            Encoding::Utf16Le => {
                out.extend_from_slice(&[0xFF, 0xFE]);
                out.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
            }
            Encoding::Utf16Be => {
                out.extend_from_slice(&[0xFE, 0xFF]);
                out.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
            }
            Encoding::Latin1 => {
                for c in text.chars() {
                    let code = c as u32;
                    if code > 0xFF {
                        bail!("cannot write \"{c}\" into a file that is not UTF-8");
                    }
                    out.push(code as u8);
                }
            }
        }
        Ok(out)
    }
}

/// The line ending the text uses: CRLF when it holds any, LF otherwise.
pub fn newline_of(text: &str) -> &'static str {
    if text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// Replace `file` with `bytes` through a temporary file beside it, so a
/// failed write never leaves it half-written (or the temporary file behind).
pub fn write_atomic(file: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let tmp = file.with_extension("loadstone-tmp");
    let result = std::fs::write(&tmp, bytes)
        .with_context(|| format!("failed to write {}", tmp.display()))
        .and_then(|()| {
            std::fs::rename(&tmp, file)
                .with_context(|| format!("failed to replace {}", file.display()))
        });
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}
