//! Immutable public program packages. Only verified files leave a private workspace.
mod json;
use crate::deployment::{plan::InstallError, state::ArchiveAsset};
use crate::release::{
    artifacts::{HashingReader, WEBSERVER_BINARY, hash_file},
    repository::{
        Architecture,
        archive::{extract_frontend_archive, pack_static_zip, reject_frontend_source_repo_markers},
    },
};
use crate::strict_tar::{self, Compression, MAX_INPUT, MAX_METADATA, invalid};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use uuid::Uuid;
pub type Result<T> = std::result::Result<T, InstallError>;
const ZIP: &str = "static.zip";
const MANIFEST: &str = "manifest.json";

pub struct Work(pub PathBuf);
impl Work {
    pub fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("lkit-package-{}", Uuid::now_v7()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Assets {
    pub webserver: ArchiveAsset,
    #[serde(rename = "static", skip_serializing_if = "Option::is_none")]
    pub pages: Option<ArchiveAsset>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Manifest {
    schema_version: u32,
    pub version: String,
    pub arch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub assets: Assets,
}
impl Manifest {
    pub fn version(&self) -> Result<semver::Version> {
        lkit_repository::parse_deploy_version(&self.version).map_err(invalid)
    }
    pub fn validate(&self) -> Result<()> {
        self.version()?;
        if self.schema_version != 1 || Architecture::from_key(&self.arch).is_none() {
            return Err(invalid("unsupported manifest schema or architecture"));
        }
        for (value, limit) in [(&self.build_id, 64), (&self.commit, 64), (&self.note, 256)] {
            if value.as_ref().is_some_and(|s| {
                s.len() > limit
                    || s.chars().any(|c| {
                        c.is_control()
                            || matches!(c,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
                    })
            }) {
                return Err(invalid("invalid build metadata"));
            }
        }
        for (asset, max) in [
            (Some(&self.assets.webserver), 1 << 30),
            (self.assets.pages.as_ref(), 128 << 20),
        ] {
            if let Some(a) = asset
                && (!(1..=max).contains(&a.size) || !lkit_repository::is_valid_sha256(&a.sha256))
            {
                return Err(invalid("invalid package asset size or sha256"));
            }
        }
        Ok(())
    }
    pub fn check_host(&self) -> Result<()> {
        if Architecture::host() != Architecture::from_key(&self.arch) {
            return Err(invalid("package architecture does not match host"));
        }
        Ok(())
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        serde_json::from_slice::<json::UniqueFields>(bytes).map_err(invalid)?;
        let m: Self = serde_json::from_slice(bytes).map_err(invalid)?;
        m.validate()?;
        Ok(m)
    }
}

pub fn identity(path: &Path) -> Result<ArchiveAsset> {
    let (sha256, size) = hash_file(path)?;
    Ok(ArchiveAsset { sha256, size })
}
pub fn open(path: &Path, limit: u64) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    let m = file.metadata()?;
    if !m.is_file() || !(1..=limit).contains(&m.len()) {
        return Err(invalid(
            "expected a bounded regular package file, use lkit package create for directories",
        ));
    }
    Ok(file)
}

pub(crate) fn elf(path: &Path) -> Result<Architecture> {
    let mut f = open(path, 1 << 30)?;
    let len = f.metadata()?.len();
    elf_reader(&mut f, len)
}

/// Validate the same headers directly from an archive entry without extracting it.
pub(crate) fn elf_reader(f: &mut impl Read, len: u64) -> Result<Architecture> {
    let mut h = [0u8; 64];
    f.read_exact(&mut h)
        .map_err(|_| invalid("truncated ELF64 header"))?;
    let word = |i: usize| u16::from_le_bytes([h[i], h[i + 1]]);
    let quad = |b: &[u8], i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    let start = quad(&h, 32);
    let count = word(56);
    if &h[..7] != b"\x7fELF\x02\x01\x01"
        || !matches!(word(16), 2 | 3)
        || h[20..24] != [1, 0, 0, 0]
        || word(52) != 64
        || word(54) != 56
        || count == 0
        || count == u16::MAX
        || start < 64
        || start.saturating_add(56 * u64::from(count)) > len
    {
        return Err(invalid(
            "expected a complete little-endian ELF64 executable or PIE",
        ));
    }
    let arch = match word(18) {
        62 => Architecture::X86_64,
        183 => Architecture::Aarch64,
        243 => Architecture::Riscv64,
        258 => Architecture::Loongarch64,
        _ => return Err(invalid("unsupported ELF machine")),
    };
    if std::io::copy(&mut f.take(start - 64), &mut std::io::sink())? != start - 64 {
        return Err(invalid("truncated ELF program header offset"));
    }
    let mut executable = false;
    for _ in 0..count {
        let mut p = [0u8; 56];
        f.read_exact(&mut p)?;
        let size = quad(&p, 32);
        if quad(&p, 8).saturating_add(size) > len {
            return Err(invalid("ELF segment outside file"));
        }
        if p[..4] == [1, 0, 0, 0] {
            if size > quad(&p, 40) {
                return Err(invalid("ELF load segment exceeds memory size"));
            }
            if p[4] & 1 == 1
                && quad(&h, 24) != 0
                && (quad(&p, 16)..quad(&p, 16).saturating_add(size)).contains(&quad(&h, 24))
            {
                executable = true;
            }
        }
    }
    if !executable {
        return Err(invalid("ELF entry point outside executable segment"));
    }
    Ok(arch)
}

pub struct VerifiedPackage {
    pub manifest: Manifest,
    pub sha256: String,
    pub work: Work,
}
impl VerifiedPackage {
    pub fn snapshot(&self) -> PathBuf {
        self.work.0.join("input.pkg")
    }
}

pub fn verify(path: &Path, expected: Option<&str>) -> Result<VerifiedPackage> {
    let work = Work::new()?;
    let mut input = HashingReader::new(open(path, MAX_INPUT)?.take(MAX_INPUT + 1));
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(work.0.join("input.pkg"))?;
    if std::io::copy(&mut input, &mut file)? > MAX_INPUT {
        return Err(invalid("package exceeds size limit"));
    }
    let sha256 = input.finish();
    if expected.is_some_and(|s| s != sha256) {
        return Err(invalid("package SHA-256 mismatch"));
    }
    file.rewind()?;
    let manifest = parse(file, Some(&work.0)).map_err(invalid)?;
    Ok(VerifiedPackage {
        manifest,
        sha256,
        work,
    })
}
/// Verify a daemon-owned upload in a private, disposable extraction directory.
#[cfg(target_os = "linux")]
pub(crate) fn verify_staged(mut file: File, workspace: &Path) -> Result<Manifest> {
    file.rewind()?;
    let mut magic = [0; 4];
    file.read_exact(&mut magic)?;
    if &magic != b"LKP1" {
        return Err(invalid("expected LKP1"));
    }
    file.rewind()?;
    fs::DirBuilder::new().mode(0o700).create(workspace)?;
    let work = Work(workspace.to_owned());
    let manifest = parse(file, Some(&work.0))?;
    manifest.check_host()?;
    Ok(manifest)
}

pub fn inspect(path: &Path) -> Result<Manifest> {
    parse(open(path, MAX_INPUT)?, None).map_err(invalid)
}
fn parse(mut file: File, out: Option<&Path>) -> Result<Manifest> {
    let mut magic = [0; 4];
    file.read_exact(&mut magic)?;
    let mut metadata = None;
    let compression = match &magic {
        b"LKB1" => return Err(invalid("private machine backup, use lkit restore --file")),
        b"LKP1" => {
            let mut rest = [0; 28];
            file.read_exact(&mut rest)?;
            if rest[..2] != [1, 0] || rest[3] != 0 || rest[8..].iter().any(|&b| b != 0) {
                return Err(invalid("unsupported LKP1 version, flags or reserved bits"));
            }
            let compression = match rest[2] {
                0 => Compression::None,
                1 => Compression::Zstd,
                2 => Compression::Gzip,
                _ => return Err(invalid("unsupported LKP1 compression")),
            };
            let size = u32::from_le_bytes(rest[4..8].try_into().unwrap());
            let m = Manifest::decode(&strict_tar::metadata(&mut file, size.into())?)?;
            if out.is_none() {
                return Ok(m);
            }
            metadata = Some(m);
            compression
        }
        _ => {
            file.rewind()?;
            Compression::sniff(magic)
        }
    };
    strict_tar::visit(file, compression, out.is_none(), |entry, body| {
        if entry.dir {
            return Err(invalid("unexpected directory in package"));
        }
        let Some(m) = &metadata else {
            if entry.name != MANIFEST {
                return Err(invalid("first entry must be manifest.json"));
            }
            metadata = Some(Manifest::decode(&strict_tar::metadata(body, entry.size)?)?);
            return Ok(());
        };
        let asset = match entry.name {
            WEBSERVER_BINARY => Some(&m.assets.webserver),
            ZIP => m.assets.pages.as_ref(),
            _ => None,
        }
        .ok_or_else(|| invalid("unexpected package entry"))?;
        if asset.size != entry.size {
            return Err(invalid("asset size mismatch"));
        }
        let dest = out
            .ok_or_else(|| invalid("missing workspace"))?
            .join(entry.name);
        let mut f = File::create_new(&dest)?;
        std::io::copy(body, &mut f)?;
        if identity(&dest)? != *asset {
            return Err(invalid("package asset SHA-256 mismatch"));
        }
        Ok(())
    })?;
    let m = metadata.ok_or_else(|| invalid("missing manifest"))?;
    if let Some(dir) = out {
        let binary = dir.join(WEBSERVER_BINARY);
        if elf(&binary)?.key() != m.arch {
            return Err(invalid("ELF architecture mismatch"));
        }
        fs::set_permissions(binary, fs::Permissions::from_mode(0o755))?;
        if let Some(asset) = &m.assets.pages {
            let zip = dir.join(ZIP);
            let mut prefix = [0; 4];
            File::open(&zip)?.read_exact(&mut prefix)?;
            if prefix != *b"PK\x03\x04" {
                return Err(invalid("package static.zip must be ZIP"));
            }
            extract_frontend_archive(&m.version()?, &zip, asset.size, &dir.join("static"))?;
        }
    }
    Ok(m)
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum Format {
    Lkp,
    Tar,
    #[value(name = "tar.gz")]
    Gzip,
    #[value(name = "tar.zst")]
    Zstd,
}

#[derive(Debug, clap::Args)]
pub struct Create {
    #[arg(long)]
    pub binary: PathBuf,
    #[arg(long)]
    pub version: String,
    #[arg(long = "static")]
    pub pages: Option<PathBuf>,
    #[arg(long)]
    pub build_id: Option<String>,
    #[arg(long)]
    pub commit: Option<String>,
    #[arg(long)]
    pub note: Option<String>,
    #[arg(long, value_enum, default_value = "lkp")]
    pub format: Format,
    #[arg(short = 'o', long)]
    pub output: PathBuf,
}
fn tar_payload<W: Write>(out: W, json: Option<&[u8]>, dir: &Path) -> Result<W> {
    let mut tar = tar::Builder::new(out);
    let mut append = |name: &str, size: u64, data: &mut dyn Read| -> Result<()> {
        let mut h = tar::Header::new_ustar();
        h.set_size(size);
        h.set_mode(if name == WEBSERVER_BINARY {
            0o755
        } else {
            0o644
        });
        tar.append_data(&mut h, name, data)?;
        Ok(())
    };
    if let Some(mut bytes) = json {
        append(MANIFEST, bytes.len() as u64, &mut bytes)?;
    }
    for name in [WEBSERVER_BINARY, ZIP] {
        if dir.join(name).is_file() {
            let mut f = File::open(dir.join(name))?;
            append(name, f.metadata()?.len(), &mut f)?;
        }
    }
    Ok(tar.into_inner()?)
}
fn encode(mut file: File, dir: &Path, m: &Manifest, format: Format) -> Result<()> {
    let json = serde_json::to_vec(m)?;
    if json.len() as u64 > MAX_METADATA {
        return Err(invalid("manifest exceeds 64 KiB"));
    }
    let mut body = Some(json.as_slice());
    if matches!(format, Format::Lkp) {
        let mut h = [0; 32];
        h[..7].copy_from_slice(b"LKP1\x01\0\x01");
        h[8..12].copy_from_slice(&(json.len() as u32).to_le_bytes());
        file.write_all(&h)?;
        file.write_all(&json)?;
        body = None;
    }
    match format {
        Format::Lkp | Format::Zstd => {
            tar_payload(zstd::Encoder::new(&mut file, 3)?, body, dir)?.finish()?;
        }
        Format::Gzip => {
            tar_payload(
                flate2::write::GzEncoder::new(&mut file, Default::default()),
                body,
                dir,
            )?
            .finish()?;
        }
        Format::Tar => {
            tar_payload(&mut file, body, dir)?;
        }
    }
    file.sync_all()?;
    Ok(())
}
fn copy_file(src: &Path, dst: &Path, max: u64) -> Result<()> {
    let mut input = open(src, max)?.take(max + 1);
    let mut out = File::create_new(dst)?;
    if std::io::copy(&mut input, &mut out)? > max {
        return Err(invalid("input size limit exceeded"));
    }
    Ok(())
}
pub fn create(args: Create) -> Result<()> {
    let Work(ref dir) = Work::new()?;
    let bin = dir.join(WEBSERVER_BINARY);
    copy_file(&args.binary, &bin, 1 << 30)?;
    let pages = if let Some(path) = args.pages {
        let zip = dir.join(ZIP);
        if fs::symlink_metadata(&path)?.is_dir() {
            reject_frontend_source_repo_markers(&path)?;
            pack_static_zip(&path, &zip)?;
        } else {
            copy_file(&path, &zip, 128 << 20)?
        }
        Some(identity(&zip)?)
    } else {
        None
    };
    let m = Manifest {
        schema_version: 1,
        version: args.version,
        arch: elf(&bin)?.key().into(),
        build_id: args.build_id,
        commit: args.commit,
        note: args.note,
        assets: Assets {
            webserver: identity(&bin)?,
            pages,
        },
    };
    m.validate()?;
    let temp = args
        .output
        .with_file_name(format!(".lkit-{}.tmp", Uuid::now_v7()));
    let f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| {
        encode(f, dir, &m, args.format)?;
        let package = verify(&temp, None)?;
        fs::hard_link(&temp, &args.output)?;
        println!("{}  {}", package.sha256, args.output.display());
        Ok(())
    })();
    let _ = fs::remove_file(&temp);
    result
}

#[cfg(test)]
pub(crate) mod tests;
