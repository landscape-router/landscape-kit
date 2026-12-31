//! `lkit flare`：Landscape Terrain 协议的 Router 侧(L2 防失联通道)。
//!
//! 子命令:`serve`(前台服务端)、`sniff`(抓包诊断)、`setup`(显示/更新 daemon
//! 托管的 `[flare]` 配置段)。Linux only:on other platforms the command is a
//! stub that exits with an error, and the server/sniff modules are not compiled
//! at all.

#[cfg(target_os = "linux")]
use std::path::PathBuf;

#[cfg(target_os = "linux")]
use clap::{Args, Subcommand};

#[cfg(target_os = "linux")]
use crate::deployment::config::FlareDevices;
#[cfg(target_os = "linux")]
use crate::flare::server::ServerConfig;
#[cfg(target_os = "linux")]
use landscape_terrain_proto::cli::{parse_devs, parse_ethertype, parse_mac, parse_port_list};
#[cfg(target_os = "linux")]
use landscape_terrain_proto::transport::Link;

#[cfg(target_os = "linux")]
#[derive(Debug, Args)]
pub struct Flare {
    #[command(subcommand)]
    cmd: Option<FlareCmd>,
}

/// 非 Linux 平台占位:clap 接受 `lkit flare` 但 run 总是报错。
#[cfg(not(target_os = "linux"))]
#[derive(Debug, Args)]
pub struct Flare {}

#[cfg(target_os = "linux")]
#[derive(Debug, Subcommand)]
enum FlareCmd {
    /// Run as the Landscape Router side (default)
    Serve(ServeArgs),
    /// Capture and decode Terrain frames, live or from a pcap file
    Sniff(SniffArgs),
    /// Show or update the daemon-hosted `[flare]` config.toml section
    Setup(SetupArgs),
}

#[cfg(target_os = "linux")]
#[derive(Debug, Args)]
pub(crate) struct ServeArgs {
    /// Optional key for discovery and port mapping. Without a key, any peer on the selected links may map allowed ports. When
    /// omitted, the LANDSCAPE_FLARE_PSK environment variable is used
    #[arg(long, value_name = "SECRET")]
    pub(crate) psk: Option<String>,

    /// Device name announced in RESP
    #[arg(long, value_name = "NAME", default_value = "landscape-router")]
    pub(crate) device_name: String,

    /// Local MAC address override (auto-detected when omitted)
    #[arg(long, value_name = "AA:BB:CC:DD:EE:FF", value_parser = parse_mac)]
    pub(crate) mac: Option<[u8; 6]>,

    /// Devices to listen on: 'any', one device, or a comma-separated list
    #[arg(long, value_name = "DEV[,DEV...]", default_value = "any")]
    pub(crate) dev: FlareDevices,

    /// Listen on all eligible interfaces except this comma-separated list
    #[arg(long, conflicts_with = "dev", value_parser = FlareDevices::exclude, value_name = "DEV[,DEV...]")]
    pub(crate) exclude_dev: Option<FlareDevices>,

    /// The ethertype value configured in Landscape (must be 0x88B5-0x88B7)
    #[arg(long, value_name = "ETHERTYPE", value_parser = parse_ethertype, default_value = "0x88b6")]
    pub(crate) ethertype: u16,

    /// Local ports the server may be asked to forward to 127.0.0.1
    #[arg(long, value_name = "P1,P2...", default_value = "22,6443")]
    pub(crate) forward_ports: String,

    /// Discovery token: only respond to DISCOVER frames carrying it
    #[arg(long, value_name = "TOKEN")]
    pub(crate) token: Option<String>,
}

#[cfg(target_os = "linux")]
impl Default for ServeArgs {
    fn default() -> Self {
        Self {
            psk: None,
            device_name: "landscape-router".to_string(),
            mac: None,
            dev: FlareDevices::All,
            exclude_dev: None,
            ethertype: 0x88B6,
            forward_ports: "22,6443".to_string(),
            token: None,
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, Args)]
struct SniffArgs {
    /// Devices to capture on: 'any', one device, or a comma-separated list
    #[arg(long, value_name = "DEV[,DEV...]", default_value = "any")]
    dev: String,

    /// The ethertype value to capture (must be 0x88B5-0x88B7)
    #[arg(long, value_name = "ETHERTYPE", value_parser = parse_ethertype, default_value = "0x88b6")]
    ethertype: u16,

    /// Read packets from a pcap file instead of a live device
    #[arg(long, value_name = "PATH")]
    file: Option<PathBuf>,

    /// List available capture devices and exit
    #[arg(long)]
    list: bool,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Args)]
pub(crate) struct SetupArgs {
    /// Enable or disable the daemon-hosted Flare service
    #[arg(long, value_name = "true|false", action = clap::ArgAction::Set)]
    pub(crate) enabled: Option<bool>,

    /// Listen on all eligible interfaces except this comma-separated list
    #[arg(long, conflicts_with = "dev", value_name = "DEV[,DEV...]")]
    pub(crate) exclude_dev: Option<String>,

    /// Allow discovery and port mapping without a PSK on all selected interfaces.
    #[arg(long, conflicts_with = "psk")]
    pub(crate) public_discovery: bool,
    /// Set a private discovery PSK
    #[arg(long, value_name = "SECRET")]
    pub(crate) psk: Option<String>,

    /// Device name announced in RESP
    #[arg(long, value_name = "NAME")]
    pub(crate) device_name: Option<String>,

    /// Local MAC address override (auto-detected when omitted)
    #[arg(long, value_name = "AA:BB:CC:DD:EE:FF", value_parser = parse_mac)]
    pub(crate) mac: Option<[u8; 6]>,

    /// Devices to listen on: 'any', one device, or a comma-separated list
    #[arg(long, value_name = "DEV[,DEV...]")]
    pub(crate) dev: Option<String>,

    /// The ethertype value configured in Landscape (must be 0x88B5-0x88B7)
    #[arg(long, value_name = "ETHERTYPE", value_parser = parse_ethertype)]
    pub(crate) ethertype: Option<u16>,

    /// Allowed local ports or ranges, e.g. 22,6443,8000-8010 (650 ports maximum)
    #[arg(long, value_name = "P1,P2...")]
    pub(crate) forward_ports: Option<String>,

    /// Discovery token: only respond to DISCOVER frames carrying it
    #[arg(long, value_name = "TOKEN")]
    pub(crate) token: Option<String>,
}

#[cfg(target_os = "linux")]
pub(crate) async fn run(args: &Flare) -> std::process::ExitCode {
    match run_inner(args).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("lkit flare: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
async fn run_inner(args: &Flare) -> Result<(), Box<dyn std::error::Error>> {
    match &args.cmd {
        Some(FlareCmd::Sniff(args)) => run_sniff(args).await,
        Some(FlareCmd::Serve(args)) => run_serve(args, None, None).await,
        Some(FlareCmd::Setup(args)) => run_setup(args),
        None => run_serve(&ServeArgs::default(), None, None).await,
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) async fn run(_args: &Flare) -> std::process::ExitCode {
    eprintln!("lkit flare: only supported on Linux");
    std::process::ExitCode::FAILURE
}

/// 以 daemon 托管方式启动 flare 服务端:由外部通过 oneshot 控制退出,
/// 不在进程内安装任何信号处理。
#[cfg(target_os = "linux")]
pub(crate) async fn run_serve(
    args: &ServeArgs,
    shutdown: Option<tokio::sync::oneshot::Receiver<()>>,
    report: Option<tokio::sync::watch::Sender<Vec<String>>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let psk = if shutdown.is_some() {
        args.psk.clone()
    } else {
        args.psk
            .clone()
            .or_else(|| std::env::var("LANDSCAPE_FLARE_PSK").ok())
    };
    if psk.as_deref() == Some("") {
        return Err("private discovery requires a nonempty PSK".into());
    }
    if args.device_name.len() > 200 || args.device_name.chars().any(char::is_control) {
        return Err("invalid device name".into());
    }
    let forward_ports = parse_port_list(&args.forward_ports)?;
    if forward_ports.len() > landscape_terrain_proto::protocol::v6::MAX_FORWARD_PORTS {
        return Err("at most 650 allowed ports fit in one session reply".into());
    }
    let cfg = ServerConfig {
        devices: args.exclude_dev.as_ref().unwrap_or(&args.dev),
        ethertype: args.ethertype,
        mac: args.mac,
        psk: psk.as_deref(),
        device_name: &args.device_name,
        forward_ports: &forward_ports,
        discover_token: args.token.as_deref().unwrap_or(""),
    };
    crate::flare::server::run(&cfg, shutdown, report).await
}

#[cfg(target_os = "linux")]
async fn run_sniff(args: &SniffArgs) -> Result<(), Box<dyn std::error::Error>> {
    if args.list {
        return crate::flare::sniff::list_devices();
    }
    let filter = crate::flare::sniff::filter_expr(args.ethertype);
    if let Some(path) = &args.file {
        println!("reading pcap file: {}", path.display());
        return crate::flare::sniff::run_offline(path, args.ethertype);
    }
    let devs = parse_devs(&args.dev)?;
    let mut link = Link::open(&devs, args.ethertype, None)?;
    println!("capturing on {} (filter: {filter})", devs.join(", "));
    crate::flare::sniff::run_live(&mut link, args.ethertype).await
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use crate::deployment::config::{FlareSection, default_flare_section, load_flare, save_flare};
    use crate::deployment::layout;

    use super::*;

    fn territory(name: &str) -> (layout::TerritoryOverride, std::path::PathBuf) {
        let temp =
            std::env::temp_dir().join(format!("lkit-flare-setup-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).unwrap();
        let guard = layout::test_territory(&temp);
        (guard, temp)
    }

    #[test]
    fn setup_and_serve_parse_device_policies() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            flare: Flare,
        }
        let (_guard, temp) = territory("device-policy");
        let cli = Cli::try_parse_from([
            "flare",
            "setup",
            "--exclude-dev",
            "eth1,eth0",
            "--enabled",
            "false",
            "--forward-ports",
            "22,8443",
        ])
        .unwrap();
        let Some(FlareCmd::Setup(args)) = cli.flare.cmd else {
            panic!()
        };
        run_setup(&args).unwrap();
        let section = load_flare().unwrap();
        assert!(!section.enabled);
        assert_eq!(section.forward_ports, [22, 8443]);
        assert_eq!(section.devices, FlareDevices::exclude("eth0,eth1").unwrap());
        let cli = Cli::try_parse_from(["flare", "serve", "--exclude-dev", "eth0"]).unwrap();
        let Some(FlareCmd::Serve(args)) = cli.flare.cmd else {
            panic!()
        };
        assert_eq!(
            args.exclude_dev,
            Some(FlareDevices::exclude("eth0").unwrap())
        );
        for command in ["setup", "serve"] {
            assert!(
                Cli::try_parse_from(["flare", command, "--dev", "eth0", "--exclude-dev", "eth1"])
                    .is_err()
            );
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn setup_without_options_only_reports_the_current_configuration() {
        let (guard, temp) = territory("view");
        save_flare(&FlareSection {
            psk: Some("a-configured-recovery-secret".into()),
            ..default_flare_section()
        })
        .unwrap();
        let args = SetupArgs {
            enabled: None,
            exclude_dev: None,
            public_discovery: false,
            psk: None,
            device_name: None,
            mac: None,
            dev: None,
            ethertype: None,
            forward_ports: None,
            token: None,
        };
        run_setup(&args).unwrap();
        let _reader = crate::daemon::test_queue_reader();
        let before = std::fs::read(layout::territory_config_file()).unwrap();
        run_setup(&args).unwrap();
        assert!(crate::preferences::inspect_frontend().is_ok());
        assert!(crate::preferences::read_frontend().is_err());
        assert!(crate::preferences::read_flare().is_err());
        assert!(
            run_setup(&SetupArgs {
                enabled: Some(false),
                ..args
            })
            .is_err()
        );
        assert_eq!(
            std::fs::read(layout::territory_config_file()).unwrap(),
            before
        );
        drop(_reader);
        let section = load_flare().unwrap();
        assert_eq!(
            section.psk.as_deref(),
            Some("a-configured-recovery-secret"),
            "a bare setup must not modify the configuration"
        );
        drop(guard);
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn setup_updates_only_the_given_fields() {
        let (guard, temp) = territory("update");
        save_flare(&FlareSection {
            psk: Some("an-existing-secret".into()),
            devices: "eth0".parse().unwrap(),
            token: Some("old-token".into()),
            ..default_flare_section()
        })
        .unwrap();
        let args = SetupArgs {
            enabled: None,
            exclude_dev: None,
            public_discovery: false,
            psk: Some("a-rotated-recovery-secret".into()),
            device_name: None,
            mac: None,
            dev: None,
            ethertype: None,
            forward_ports: None,
            token: Some("new-token".into()),
        };
        run_setup(&args).unwrap();
        let section = load_flare().unwrap();
        assert_eq!(section.psk.as_deref(), Some("a-rotated-recovery-secret"));
        assert_eq!(section.token.as_deref(), Some("new-token"));
        assert_eq!(
            section.devices.names(),
            ["eth0"],
            "unset fields must keep their current values"
        );
        drop(guard);
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn setup_rejects_a_short_psk_without_writing() {
        let (guard, temp) = territory("short");
        save_flare(&FlareSection {
            psk: Some("an-existing-secret".into()),
            ..default_flare_section()
        })
        .unwrap();
        let args = SetupArgs {
            enabled: None,
            exclude_dev: None,
            public_discovery: false,
            psk: Some("short".into()),
            device_name: None,
            mac: None,
            dev: None,
            ethertype: None,
            forward_ports: None,
            token: None,
        };
        assert!(run_setup(&args).is_err());
        assert_eq!(
            load_flare().unwrap().psk.as_deref(),
            Some("an-existing-secret"),
            "a rejected setup must not touch the configuration"
        );
        drop(guard);
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn setup_creates_a_minimal_section_when_missing() {
        let (guard, temp) = territory("create");
        let args = SetupArgs {
            enabled: None,
            exclude_dev: None,
            public_discovery: false,
            psk: Some("a-brand-new-recovery-secret".into()),
            device_name: None,
            mac: None,
            dev: None,
            ethertype: None,
            forward_ports: None,
            token: None,
        };
        run_setup(&args).unwrap();
        let section = load_flare().unwrap();
        assert_eq!(section.psk.as_deref(), Some("a-brand-new-recovery-secret"));
        assert_eq!(section.device_name, "landscape-router");
        drop(guard);
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn setup_port_ranges_are_bounded_and_ordered() {
        use crate::deployment::config::flare_settings::ports;
        assert_eq!(
            ports("22, 8080-8082,65535").unwrap(),
            [22, 8080, 8081, 8082, 65535]
        );
        assert_eq!(ports("1-650").unwrap().len(), 650);
        for bad in [
            "", "0", "0-10", "65536", "1-65535", "2-1", "80,1-650", "1-2-3", "3,,4",
        ] {
            assert!(ports(bad).is_err());
        }
    }

    #[test]
    fn setup_validates_devices_and_forward_ports() {
        let (guard, temp) = territory("validate");
        let invalid_dev = SetupArgs {
            enabled: None,
            exclude_dev: None,
            public_discovery: false,
            psk: Some("a-recovery-secret".into()),
            device_name: None,
            mac: None,
            dev: Some("any,eth0".into()),
            ethertype: None,
            forward_ports: None,
            token: None,
        };
        assert!(run_setup(&invalid_dev).is_err());
        let invalid_ports = SetupArgs {
            enabled: None,
            exclude_dev: None,
            public_discovery: false,
            psk: Some("a-recovery-secret".into()),
            device_name: None,
            mac: None,
            dev: None,
            ethertype: None,
            forward_ports: Some("22,not-a-port".into()),
            token: None,
        };
        assert!(run_setup(&invalid_ports).is_err());
        drop(guard);
        let _ = std::fs::remove_dir_all(&temp);
    }
}

/// 显示或更新 daemon 托管的 `[flare]` 配置段。带任一修改选项时,在既有配置
/// 基础上覆盖对应字段并写回 `config.toml`(daemon 最多 2 秒后自动拾取);
/// 不带选项时仅显示配置摘要和可用的运行状态，不输出密钥。
#[cfg(target_os = "linux")]
fn run_setup(args: &SetupArgs) -> Result<(), Box<dyn std::error::Error>> {
    use crate::deployment::config::{
        FLARE_PSK_MIN_LENGTH,
        flare_settings::{Patch, ports},
    };
    let modifying = args.enabled.is_some()
        || args.exclude_dev.is_some()
        || args.public_discovery
        || args.psk.is_some()
        || args.device_name.is_some()
        || args.mac.is_some()
        || args.dev.is_some()
        || args.ethertype.is_some()
        || args.forward_ports.is_some()
        || args.token.is_some();
    if !modifying {
        let section = crate::preferences::inspect_flare()?;
        println!("flare: public discovery: {}", section.public_discovery);
        if let Some(fingerprint) = section.fingerprint.as_ref() {
            println!("flare: device fingerprint: {fingerprint}");
        }
        println!(
            "flare: device {} (ethertype 0x{:04x}), forward ports: {}",
            section.device_name,
            section.ethertype,
            section.ports_csv()
        );
        println!("flare: enabled: {}", section.enabled);
        println!(
            "flare: devices: {} [{}]",
            section.devices.mode(),
            section.devices.names().join(", ")
        );
        println!("flare: psk configured: {}", section.psk_set);
        println!("flare: discovery token configured: {}", section.token_set);
        if let Some(runtime) = section.runtime {
            println!("flare: state: {:?}", runtime.state);
            println!("flare: listening: {}", runtime.listening.join(", "));
            if !runtime.missing.is_empty() {
                println!("flare: unavailable: {}", runtime.missing.join(", "));
            }
        } else {
            println!("flare: runtime status unavailable");
        }
        return Ok(());
    }
    let section = crate::preferences::read_flare()?;
    if args
        .psk
        .as_ref()
        .is_some_and(|psk| psk.len() < FLARE_PSK_MIN_LENGTH)
    {
        return Err(
            format!("the flare psk must be at least {FLARE_PSK_MIN_LENGTH} characters").into(),
        );
    }
    let devices = match (&args.dev, &args.exclude_dev) {
        (Some(dev), None) => Some(dev.parse::<FlareDevices>()?),
        (None, Some(dev)) => Some(FlareDevices::exclude(dev)?),
        (None, None) => None,
        _ => return Err("--dev and --exclude-dev are mutually exclusive".into()),
    };
    let forward_ports = args
        .forward_ports
        .as_deref()
        .map(ports)
        .transpose()
        .map_err(|_| crate::tr!(crate::keys::CONSOLE_FLARE_INVALID_PORTS))?;
    let patch = Patch {
        revision: section.revision,
        enabled: args.enabled,
        public_discovery: if args.public_discovery {
            Some(true)
        } else {
            args.psk.as_ref().map(|_| false)
        },
        psk: args.psk.clone().map(Some),
        token: args.token.clone().map(Some),
        device_name: args.device_name.clone(),
        mac: args
            .mac
            .map(|mac| Some(landscape_terrain_proto::transport::fmt_mac(&mac))),
        devices,
        ethertype: args.ethertype,
        forward_ports,
    };
    crate::preferences::patch_flare(patch)?;
    println!("flare: configuration saved");
    Ok(())
}
