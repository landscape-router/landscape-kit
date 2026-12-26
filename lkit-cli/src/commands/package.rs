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
