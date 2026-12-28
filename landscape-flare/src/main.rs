mod client;
mod i18n;
mod task_names;
mod tui;

use clap::{Args, Parser, Subcommand};
use client::{ClientConfig, Forward, LogSink};
use landscape_terrain_proto::cli::{parse_devs, parse_ethertype, parse_forward, parse_mac};

rust_i18n::i18n!("locales", fallback = "en");

#[derive(Parser)]
#[command(
    name = "lflare",
    about = "Connect to a Landscape Router over layer-2",
    long_about = concat!(
        "Landscape L2 client.\n\n",
        "With no subcommand lflare lists available devices. Select a router,\n",
        "confirm its fingerprint, then manage port mappings.\n",
        "Scripts and automation should use the `cli` subcommand with flags."
    )
)]
struct Cli {
    /// TUI language: en or zh; omitted uses LKIT_LANG and the system locale
    #[arg(long, value_name = "LANG", value_parser = i18n::parse_arg)]
    lang: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Command-line mode: connect with flags (script-friendly)
    #[command(name = "cli")]
    Cli(CliArgs),
    /// List Terrain v6 devices on a single interface
    Discover(DiscoveryArgs),
}

#[derive(Args)]
struct DiscoveryArgs {
    #[arg(long)]
    dev: Option<String>,
    #[arg(long, default_value="0x88b6", value_parser=parse_ethertype)]
    ethertype: u16,
    /// Discovery PSK (also accepted via LANDSCAPE_FLARE_PSK)
    #[arg(long)]
    psk: Option<String>,
    #[arg(long)]
    token: Option<String>,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct CliArgs {
    /// Full device fingerprint, confirmed for this connection
    #[arg(long, conflicts_with = "legacy")]
    target: Option<String>,
    /// Use the old recovery-code protocol to connect to a v5 daemon
    #[arg(long)]
    legacy: bool,
    /// Private discovery PSK, or the old recovery code with --legacy; when
    /// omitted, the LANDSCAPE_FLARE_PSK environment variable is used
    #[arg(long, value_name = "SECRET")]
    psk: Option<String>,

    /// Username for the legacy v5 recovery-code exchange
    #[arg(long, conflicts_with = "target", value_name = "NAME")]
    user: Option<String>,

    /// Client name in legacy v5 discovery
    #[arg(long, value_name = "NAME", default_value = "pc")]
    client_name: String,

    /// Local MAC address override (auto-detected when omitted)
    #[arg(long, value_name = "AA:BB:CC:DD:EE:FF", value_parser = parse_mac)]
    mac: Option<[u8; 6]>,

    /// Device to send and receive on (default: interface with the default route)
    #[arg(long, value_name = "DEVICE")]
    dev: Option<String>,

    /// The ethertype value configured in Landscape (must be 0x88B5-0x88B7)
    #[arg(long, value_name = "ETHERTYPE", value_parser = parse_ethertype, default_value = "0x88b6")]
    ethertype: u16,

    /// Forward a local port to the router's 127.0.0.1, repeatable:
    /// --forward 2222:22 listens on 127.0.0.1:2222 and connects to the
    /// router's 127.0.0.1:22
    #[arg(long, value_name = "LOCAL:DST", value_parser = parse_forward)]
    forward: Vec<Forward>,

    /// Discovery token carried in DISCOVER; the server stays silent
    /// without it (must match the server's --token)
    #[arg(long, value_name = "TOKEN")]
    token: Option<String>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name_fn(
            landscape_terrain_proto::concurrency::runtime_thread_name_fn(task_names::RUNTIME),
        )
        .build()?
        .block_on(async_main())
}

async fn async_main() -> Result<(), Box<dyn std::error::Error>> {
    i18n::preconfigure(std::env::args_os());
    let cli = Cli::parse();
    i18n::configure(i18n::resolve(cli.lang.as_deref()));
    match cli.command {
        None => tui::run().await,
        Some(Command::Discover(args)) => {
            let devs = args
                .dev
                .as_deref()
                .map(parse_devs)
                .transpose()?
                .unwrap_or_default();
            let psk = args
                .psk
                .or_else(|| std::env::var("LANDSCAPE_FLARE_PSK").ok());
            let gate = landscape_terrain_proto::protocol::v6::Discovery::new(psk.as_deref());
            let found = client::rescue::discover(
                &devs,
                args.ethertype,
                None,
                &gate,
                args.token.as_deref().unwrap_or(""),
            )
            .await?;
            if args.json {
                let list: Vec<_> = found
                    .iter()
                    .map(|device| {
                        serde_json::json!({
                            "name": device.name,
                            "fingerprint": device.fingerprint,
                            "mac": landscape_terrain_proto::transport::fmt_mac(&device.mac),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string(&list)?);
            } else {
                for d in found {
                    println!("{}  {}", d.fingerprint, d.name);
                }
            }
            Ok(())
        }
        Some(Command::Cli(args)) => run_cli(&args).await,
    }
}

async fn run_cli(cli: &CliArgs) -> Result<(), Box<dyn std::error::Error>> {
    let psk = cli
        .psk
        .clone()
        .or_else(|| std::env::var("LANDSCAPE_FLARE_PSK").ok());
    let devs = match cli.dev {
        Some(ref dev) => parse_devs(dev)?,
        None => Vec::new(),
    };
    if devs.iter().any(|d| d == "any") {
        return Err(
            "client cannot run on 'any' (all interfaces), specify one device with --dev".into(),
        );
    }
    if devs.len() > 1 {
        return Err("client runs on a single device, --dev accepts one device".into());
    }
    let cfg = ClientConfig {
        devs: &devs,
        ethertype: cli.ethertype,
        mac: cli.mac,
        user: cli.user.as_deref().unwrap_or("admin"),
        psk: psk.as_deref().unwrap_or(""),
        client_name: &cli.client_name,
        forwards: &cli.forward,
        token: cli.token.as_deref().unwrap_or(""),
        log: LogSink::Stdio,
        shutdown: None,
        forward_control: None,
        events: None,
    };
    if let Some(target) = &cli.target {
        let gate = landscape_terrain_proto::protocol::v6::Discovery::new(psk.as_deref());
        let device = client::rescue::discover(&devs, cli.ethertype, cli.mac, &gate, cfg.token)
            .await?
            .into_iter()
            .find(|d| d.fingerprint.eq_ignore_ascii_case(target))
            .ok_or("selected fingerprint not found")?;
        let conn = client::rescue::connect(&devs, cli.ethertype, cli.mac, &gate, device).await?;
        conn.run(cfg).await
    } else {
        if !cli.legacy && psk.is_none() {
            return Err(
                "select a device with --target, or use --legacy with an old recovery code".into(),
            );
        }
        if psk.is_none() {
            return Err("legacy connections require the old recovery code".into());
        }
        client::run(cfg).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_mapping_takes_no_account_credentials() {
        let args = [
            "lflare",
            "cli",
            "--target",
            "device",
            "--forward",
            "2222:22",
        ];
        assert!(Cli::try_parse_from(args).is_ok());
        for flag in ["--auth", "--password-file", "--user"] {
            assert!(
                Cli::try_parse_from(args.into_iter().chain([flag, "unused"])).is_err(),
                "unexpectedly accepted {flag} with --target"
            );
        }
        assert!(
            Cli::try_parse_from([
                "lflare", "cli", "--legacy", "--user", "admin", "--psk", "key"
            ])
            .is_ok()
        );
    }
}
