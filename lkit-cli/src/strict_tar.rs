//! Physical tar records only. High-level tar iterators can hide extension records.
use crate::deployment::plan::InstallError;
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read};

pub const MAX_INPUT: u64 = 512 << 20;
pub const MAX_METADATA: u64 = 65536;
pub fn invalid(msg: impl ToString) -> InstallError {
    InstallError::ParameterUsage(msg.to_string())
}
#[derive(Clone, Copy)]
pub enum Compression {
    None,
    Zstd,
    Gzip,
}
impl Compression {
    pub fn sniff(bytes: [u8; 4]) -> Self {
        match bytes {
            [0x28, 0xb5, 0x2f, 0xfd] => Self::Zstd,
            [31, 139, ..] => Self::Gzip,
            _ => Self::None,
        }
    }
}

pub struct Entry<'a> {
    pub name: &'a str,
    pub size: u64,
    pub dir: bool,
    pub first: bool,
}
pub fn metadata(reader: &mut dyn Read, size: u64) -> Result<Vec<u8>, InstallError> {
    if !(1..=MAX_METADATA).contains(&size) {
        return Err(invalid("invalid metadata size (max 64 KiB)"));
    }
    let mut bytes = vec![0; size as usize];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub fn visit(
    input: impl Read,
    compression: Compression,
    preview: bool,
    mut consume: impl FnMut(Entry<'_>, &mut dyn Read) -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    let mut raw = BufReader::new(input);
    let mut decoded: Box<dyn Read + '_> = match compression {
        Compression::None => Box::new(&mut raw),
        Compression::Gzip => Box::new(flate2::bufread::GzDecoder::new(&mut raw)),
        Compression::Zstd => {
            let mut decoder = zstd::stream::read::Decoder::with_buffer(&mut raw)?.single_frame();
            decoder.window_log_max(27)?;
            Box::new(decoder)
        }
    };
    // Bound headers, data, padding and trailing zeros together.
    let mut stream = decoded.by_ref().take((1 << 30) + MAX_INPUT + (64 << 20));
    let mut seen = HashSet::new();
    let mut block = [0; 512];
    loop {
        stream.read_exact(&mut block)?;
        if block == [0; 512] {
            if seen.is_empty() {
                return Err(invalid("empty tar archive"));
            }
            stream.read_exact(&mut block)?;
            loop {
                if block != [0; 512] {
                    return Err(invalid("invalid tar end blocks or trailing data"));
                }
                if stream.read(&mut block[..1])? == 0 {
                    break;
                }
                stream.read_exact(&mut block[1..])?;
            }
            break;
        }
        let header = tar::Header::from_byte_slice(&block);
        let sum = block[..148]
            .iter()
            .chain(&block[156..])
            .map(|&n| u32::from(n))
            .sum::<u32>()
            + 8 * 32;
        if header.cksum()? != sum || header.as_ustar().is_none() && header.as_gnu().is_none() {
            return Err(invalid("invalid tar header or checksum"));
        }
        let dir = match block[156] {
            0 | b'0' => false,
            b'5' => true,
            _ => return Err(invalid("unsupported tar entry type")),
        };
        let size = header.entry_size()?;
        if dir && size != 0 || size > 1 << 30 || block[157..257].iter().any(|&b| b != 0) {
            return Err(invalid("invalid tar entry size or link"));
        }
        let hidden = |field: &[u8]| {
            field
                .iter()
                .position(|&b| b == 0)
                .is_some_and(|i| field[i..].iter().any(|&b| b != 0))
        };
        if hidden(&block[..100]) || header.as_ustar().is_some() && hidden(&block[345..500]) {
            return Err(invalid("ambiguous tar entry name"));
        }
        let path = header.path_bytes();
        let name = std::str::from_utf8(&path).map_err(invalid)?;
        let parts = lkit_repository::strict_zip_path_parts(name).map_err(invalid)?;
        if name.is_empty()
            || name.chars().any(char::is_control)
            || !dir && name.ends_with('/')
            || parts.len() > 64
            || seen.len() >= 50_000
            || !seen.insert(parts.join("/"))
        {
            return Err(invalid("unsafe, duplicate or excessive tar entry"));
        }
        let mut body = stream.by_ref().take(size);
        consume(
            Entry {
                name,
                size,
                dir,
                first: seen.len() == 1,
            },
            &mut body,
        )?;
        if body.limit() != 0 {
            return Err(invalid("truncated or unconsumed tar entry"));
        }
        if preview {
            return Ok(());
        }
        let pad = ((512 - size % 512) % 512) as usize;
        stream.read_exact(&mut block[..pad])?;
        if block[..pad].iter().any(|&b| b != 0) {
            return Err(invalid("nonzero tar padding"));
        }
    }
    if stream.limit() == 0 {
        return Err(invalid("tar expansion limit exceeded"));
    }
    drop(decoded);
    if !raw.fill_buf()?.is_empty() {
        return Err(invalid("trailing compressed data or multiple members"));
    }
    Ok(())
}
