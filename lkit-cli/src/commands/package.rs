use crate::package::*;
use crate::release::{
    artifacts::{WEBSERVER_BINARY, fetch_static_asset, fetch_webserver_asset},
    repository::{Architecture, provider_for},
};
use crate::strict_tar::invalid;
use std::{path::PathBuf, process::ExitCode};

#[derive(Debug, clap::Args)]
pub struct Package {
    #[command(subcommand)]
    action: Action,
}
#[derive(Debug, clap::Subcommand)]
enum Action {
    Create(Create),
    Inspect {
        file: PathBuf,
        #[arg(long)]
        verify: bool,
    },
    Fetch {
        #[arg(long)]
        version: String,
        #[arg(long)]
        arch: Option<String>,
        #[arg(long,num_args=0..=1)]
        repository: Option<Option<String>>,
        #[arg(short = 'o', long)]
        output: PathBuf,
    },
}
pub async fn run(args: Package) -> ExitCode {
    match execute(args.action).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("package: {e}");
            super::manage::exit_code(&e)
        }
    }
}
async fn execute(action: Action) -> Result<()> {
    match action {
        Action::Create(args) => create(args),
        Action::Inspect { file, verify: full } => {
            let manifest = if full {
                let p = verify(&file, None)?;
                println!("Verified payload, SHA-256 {}", p.sha256);
                p.manifest
            } else {
                let m = inspect(&file)?;
                println!("Metadata only. Payload has not been verified.");
                m
            };
            println!("{}", serde_json::to_string_pretty(&manifest)?);
            Ok(())
        }
        Action::Fetch {
            version,
            arch,
            repository,
            output,
        } => {
            let v = lkit_repository::parse_stable_version(&version).map_err(invalid)?;
            let architecture =
                Architecture::from_key(arch.as_deref().unwrap_or(std::env::consts::ARCH))
                    .ok_or_else(|| invalid("unknown architecture"))?;
            let spec = super::manage::repository_override(&repository)
                .map(Ok)
                .unwrap_or_else(crate::deployment::config::resolve_default_choice)?
                .resolve()?;
            let release = provider_for(spec.kind, &spec.location)?
                .release(&v, architecture)
                .await?;
            let work = Work::new()?;
            fetch_webserver_asset(&release, &work.0).await?;
            fetch_static_asset(&release, &work.0).await?;
            let binary = work.0.join(WEBSERVER_BINARY);
            if crate::package::elf(&binary)? != architecture {
                return Err(invalid("downloaded architecture mismatch"));
            }
            create(Create {
                binary,
                version,
                pages: Some(work.0.join("static.zip")),
                build_id: None,
                commit: None,
                note: None,
                format: Format::Lkp,
                output,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::artifacts::hex;
    use crate::release::repository::test_server::{TestResponse, TestServer};
    use sha2::{Digest, Sha256};

    #[tokio::test]
    async fn fetch_repackages_a_verified_cross_arch_release_for_offline_use() {
        let work = Work::new().unwrap();
        let _guard = crate::deployment::layout::test_territory(&work.0.join("territory"));
        let binary = crate::package::tests::synthetic_elf(183);
        let compressed = zstd::encode_all(binary.as_slice(), 3).unwrap();
        let pages = work.0.join("site");
        std::fs::create_dir(&pages).unwrap();
        std::fs::write(pages.join("index.html"), b"offline").unwrap();
        let zip = work.0.join("static.zip");
        crate::release::repository::archive::pack_static_zip(&pages, &zip).unwrap();
        let zip = std::fs::read(zip).unwrap();
        let asset = |name: &str, bytes: &[u8]| serde_json::json!({"url":name,"size":bytes.len(),"sha256":hex(&Sha256::digest(bytes))});
        let manifest=serde_json::json!({
            "protocol_version":1, "version":"1.2.3",
            "assets":{"webserver":{"aarch64":asset("landscape-webserver-aarch64.zst",&compressed)},"static":asset("static.zip",&zip)}
        }).to_string().into_bytes();
        let server = TestServer::start(move |path| match path {
            "/repository.json" => TestResponse::ok(br#"{"protocol_version":1}"#.to_vec()),
            "/releases/1.2.3/manifest.json" => TestResponse::ok(manifest.clone()),
            "/releases/1.2.3/landscape-webserver-aarch64.zst" => {
                TestResponse::ok(compressed.clone())
            }
            "/releases/1.2.3/static.zip" => TestResponse::ok(zip.clone()),
            _ => TestResponse::status(404, "not found", vec![]),
        });
        let output = work.0.join("offline.lkp");
        let fetch = |version: &str| Action::Fetch {
            version: version.into(),
            arch: Some("aarch64".into()),
            repository: Some(Some(server.base.clone())),
            output: output.clone(),
        };
        assert!(execute(fetch("1.2.3-beta.1")).await.is_err());
        assert!(server.request_paths().is_empty());
        execute(fetch("1.2.3")).await.unwrap();
        let package = verify(&output, None).unwrap();
        assert_eq!(package.manifest.arch, "aarch64");
        assert_eq!(
            std::fs::read(package.work.0.join(WEBSERVER_BINARY)).unwrap(),
            binary
        );
        assert_eq!(
            std::fs::read(package.work.0.join("static/index.html")).unwrap(),
            b"offline"
        );
    }
}
