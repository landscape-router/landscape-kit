use super::*;
pub(crate) fn host_elf() -> [u8; 128] {
    synthetic_elf(match Architecture::host().unwrap() {
        Architecture::X86_64 => 62,
        Architecture::Aarch64 => 183,
        Architecture::Riscv64 => 243,
        Architecture::Loongarch64 => 258,
    })
}

pub(crate) fn foreign_elf() -> [u8; 128] {
    synthetic_elf(if Architecture::host() == Some(Architecture::X86_64) {
        183
    } else {
        62
    })
}

pub(crate) fn synthetic_elf(machine: u16) -> [u8; 128] {
    let mut b = [0u8; 128];
    b[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    b[16] = 3;
    b[18..20].copy_from_slice(&machine.to_le_bytes());
    b[20] = 1;
    b[24] = 120;
    b[32] = 64;
    b[52] = 64;
    b[54] = 56;
    b[56] = 1;
    b[64] = 1;
    b[68] = 5;
    b[96] = 128;
    b[104] = 128;
    b
}
pub(crate) fn fixture(dir: &Path, format: Format, pages: bool) -> PathBuf {
    let bin = dir.join("elf");
    fs::write(&bin, synthetic_elf(62)).unwrap();
    let frontend = dir.join("web");
    fs::create_dir_all(&frontend).unwrap();
    fs::write(frontend.join("index.html"), b"package").unwrap();
    let output = dir.join(Uuid::now_v7().to_string());
    create(Create {
        binary: bin,
        version: "1.1.0-dev.2".into(),
        pages: pages.then_some(frontend),
        build_id: Some("nightly".into()),
        note: None,
        commit: None,
        format,
        output: output.clone(),
    })
    .unwrap();
    output
}
#[test]
fn verified_snapshot_survives_input_rebuild() {
    let w = Work::new().unwrap();
    let path = fixture(&w.0, Format::Lkp, false);
    let p = verify(&path, None).unwrap();
    fs::write(path, b"rebuilt in place").unwrap();
    assert_eq!(identity(&p.snapshot()).unwrap().sha256, p.sha256);
    assert_eq!(inspect(&p.snapshot()).unwrap().version, p.manifest.version);
}

#[test]
fn formats_share_verification_and_reject_trailing_data() {
    let work = Work::new().unwrap();
    for format in [Format::Lkp, Format::Tar, Format::Gzip, Format::Zstd] {
        let path = fixture(&work.0, format, true);
        let m = inspect(&path).unwrap();
        assert_eq!(m.version, "1.1.0-dev.2");
        let p = verify(&path, None).unwrap();
        assert_eq!(p.manifest.assets.webserver, m.assets.webserver);
        assert!(verify(&path, Some(&"a".repeat(64))).is_err());
        let data = fs::read(&path).unwrap();
        for bad in [
            [&data[..], &data[..]].concat(),
            data[..data.len() - 1].to_vec(),
            [&data[..], b"x"].concat(),
        ] {
            fs::write(&path, bad).unwrap();
            assert!(verify(&path, None).is_err());
        }
    }
}
#[test]
fn magic_header_manifest_and_elf_bounds_are_mandatory() {
    let work = Work::new().unwrap();
    let path = fixture(&work.0, Format::Lkp, false);
    let data = fs::read(&path).unwrap();
    for i in [4, 6, 7, 11, 12, 31] {
        let mut bad = data.clone();
        bad[i] = 255;
        fs::write(&path, bad).unwrap();
        assert!(inspect(&path).is_err());
    }
    fs::write(&path, b"LKB1").unwrap();
    assert!(inspect(&path).unwrap_err().to_string().contains("restore"));
    fs::write(&path, synthetic_elf(183)).unwrap();
    assert_eq!(elf(&path).unwrap(), Architecture::Aarch64);
    for idx in [0, 4, 5, 16, 18, 32, 54, 56, 68, 96] {
        let mut bad = synthetic_elf(62);
        bad[idx] = 0;
        fs::write(&path, bad).unwrap();
        assert!(elf(&path).is_err(), "{idx}");
    }
    let path = fixture(&work.0, Format::Tar, false);
    let mut m = inspect(&path).unwrap();
    m.arch = if Architecture::host() == Some(Architecture::Aarch64) {
        "x86_64"
    } else {
        "aarch64"
    }
    .into();
    assert!(m.check_host().is_err());
    let json = serde_json::to_string(&m).unwrap();
    assert!(
        Manifest::decode(
            json.replace(
                "{\"schema_version\":1",
                "{\"schema_version\":1,\"schema_version\":1"
            )
            .as_bytes()
        )
        .is_err()
    );
    m.version = "1.0.0+build".into();
    assert!(m.validate().is_err());
    assert!(verify(&work.0, None).is_err());
}
#[test]
fn rejects_duplicate_unknown_special_or_reordered_payload() {
    let work = Work::new().unwrap();
    let path = fixture(&work.0, Format::Tar, false);
    let data = fs::read(&path).unwrap();
    let a = &data[..1024];
    let b = &data[1024..2048];
    let end = &data[2048..];
    for bad in [
        [a, a, b, end].concat(),
        [a, b, b, end].concat(),
        [b, a, end].concat(),
        [a, end].concat(),
    ] {
        fs::write(&path, bad).unwrap();
        assert!(verify(&path, None).is_err());
    }
    for kind in *b"1235SxgLK0" {
        let mut bad = data.clone();
        let h = tar::Header::from_byte_slice(&bad[1024..1536]);
        let mut h = h.clone();
        h.set_entry_type(tar::EntryType::new(kind));
        if kind == b'0' {
            h.set_path("unexpected").unwrap()
        }
        h.set_cksum();
        bad[1024..1536].copy_from_slice(h.as_bytes());
        fs::write(&path, bad).unwrap();
        assert!(verify(&path, None).is_err());
    }
}

#[test]
fn manifest_extensions_are_allowed_only_with_unique_keys() {
    let work = Work::new().unwrap();
    let path = fixture(&work.0, Format::Lkp, false);
    let m = inspect(&path).unwrap();
    let json = serde_json::to_string(&m).unwrap();
    let extension = |fragment: &str| format!("{{{fragment},{}", &json[1..]);
    assert!(
        Manifest::decode(extension(r#""extension":[true,false,null,1.5,{"k":1}]"#).as_bytes())
            .is_ok()
    );
    for bad in [
        r#""extension":1,"extension":2"#,
        r#""extension":[{"x":0,"\u0078":1}]"#,
        r#""extension":{"nested":{"k":null,"k":-1}}"#,
    ] {
        assert!(Manifest::decode(extension(bad).as_bytes()).is_err());
    }
}

#[test]
fn lkp_payload_encodings_are_equivalent_and_reject_extra_members() {
    let work = Work::new().unwrap();
    let path = fixture(&work.0, Format::Lkp, true);
    let lkp = fs::read(&path).unwrap();
    let offset = 32 + u32::from_le_bytes(lkp[8..12].try_into().unwrap()) as usize;
    let tar = zstd::decode_all(&lkp[offset..]).unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar).unwrap();
    for (kind, payload) in [
        (0, tar),
        (1, lkp[offset..].to_vec()),
        (2, gz.finish().unwrap()),
    ] {
        let mut bytes = lkp[..offset].to_vec();
        bytes[6] = kind;
        bytes.extend_from_slice(&payload);
        fs::write(&path, &bytes).unwrap();
        let p = verify(&path, None).unwrap();
        assert_eq!(
            fs::read(p.work.0.join(WEBSERVER_BINARY)).unwrap(),
            synthetic_elf(62)
        );
        bytes.extend_from_slice(&payload);
        fs::write(&path, &bytes).unwrap();
        assert!(verify(&path, None).is_err());
    }
}

#[test]
fn only_header_inspection_can_skip_corrupt_content_and_asset_limits_are_enforced() {
    let work = Work::new().unwrap();
    let path = fixture(&work.0, Format::Tar, true);
    let mut m = inspect(&path).unwrap();
    let mut data = fs::read(&path).unwrap();
    data[1536] ^= 1;
    fs::write(&path, data).unwrap();
    assert!(inspect(&path).is_ok());
    assert!(verify(&path, None).is_err());
    m.assets.webserver.size = (1 << 30) + 1;
    assert!(m.validate().is_err());
    m.assets.webserver.size = 128;
    m.assets.pages.as_mut().unwrap().size = (128 << 20) + 1;
    assert!(m.validate().is_err());
    let link = work.0.join("renamed.tar.gz");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(inspect(&link).is_err());
    let zip = work.0.join("static.zip");
    fs::write(&zip, b"not an archive").unwrap();
    let output = work.0.join("unsafe.lkp");
    let args = |pages| Create {
        binary: work.0.join("elf"),
        version: "1.1.0".into(),
        format: Format::Lkp,
        output: output.clone(),
        pages: Some(pages),
        commit: None,
        note: None,
        build_id: None,
    };
    assert!(create(args(zip)).is_err());
    fs::write(work.0.join("web/package.json"), b"{}").unwrap();
    assert!(create(args(work.0.join("web"))).is_err());
    assert!(!output.exists());
}
