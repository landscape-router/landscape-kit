use super::*;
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
