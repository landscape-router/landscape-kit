//! Interactive preference writes go through the daemon once it is installed.
#[cfg(target_os = "linux")]
use crate::daemon_client::config as remote;
use crate::deployment::config::flare_settings::{self, Patch, Secret, View};
use crate::deployment::config::preferences::{self as local, ProxyPatch, ProxyView};
use crate::deployment::config::{frontend_settings, sources};
use crate::deployment::plan::InstallError;

#[cfg(target_os = "linux")]
fn managed() -> bool {
    use crate::deployment::layout;
    crate::daemon_protocol::socket_path().exists()
        || crate::daemon::is_running()
        || ((layout::lkit_territory() == std::path::Path::new(layout::LKIT_TERRITORY)
            || std::env::var_os("LKIT_GLOBAL_DIR").is_some_and(|v| !v.is_empty()))
            && crate::commands::lkit_self::unit_origin_dir()
                .join("lkit.service")
                .exists())
}

fn message(code: &str) -> String {
    match code {
        "config_changed" => crate::tr!(crate::keys::CONSOLE_CONFIG_CHANGED),
        "daemon_offline" | "daemon_unavailable" => {
            crate::tr!(crate::keys::CONSOLE_CONFIG_DAEMON_UNAVAILABLE)
        }
        "invalid_proxy" => crate::tr!(crate::keys::CONSOLE_PROXY_INVALID_SETTINGS),
        _ => crate::tr!(crate::keys::CONSOLE_CONFIG_UNAVAILABLE),
    }
}

#[cfg(not(test))]
pub(crate) fn write_language(language: crate::i18n::Language) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if managed() {
        return remote::write_language(language).map_err(message);
    }
    crate::deployment::config::write_language(language).map_err(|_| message("config_write_failed"))
}

pub(crate) fn read_proxy() -> Result<ProxyView, String> {
    #[cfg(target_os = "linux")]
    if managed() {
        return remote::read_proxy().map_err(message);
    }
    local::read_proxy().map_err(message)
}

pub(crate) fn patch_proxy(patch: ProxyPatch) -> Result<ProxyView, String> {
    #[cfg(target_os = "linux")]
    if managed() {
        return remote::patch_proxy(patch).map_err(message);
    }
    local::patch_proxy(patch).map_err(message)
}

fn flare_message(code: &str) -> String {
    match code {
        "config_changed" => crate::tr!(crate::keys::CONSOLE_FLARE_CHANGED),
        "invalid_flare" => crate::tr!(crate::keys::CONSOLE_FLARE_INVALID),
        _ => message(code),
    }
}

// Only diagnostic CLI commands may inspect saved settings without the daemon.
// A live rejection or malformed response must remain visible.
#[cfg(target_os = "linux")]
fn inspect<T>(
    remote: impl FnOnce() -> Result<T, &'static str>,
    local: impl FnOnce() -> Result<T, &'static str>,
) -> Result<T, &'static str> {
    if managed() {
        match remote() {
            Err("daemon_offline") => eprintln!("daemon unavailable; showing saved local settings"),
            result => return result,
        }
    }
    local()
}

#[cfg(target_os = "linux")]
pub(crate) fn inspect_flare() -> Result<View, String> {
    inspect(remote::read_flare, flare_settings::read).map_err(flare_message)
}

pub(crate) fn inspect_frontend() -> Result<frontend_settings::View, InstallError> {
    #[cfg(target_os = "linux")]
    return inspect(remote::read_frontend, frontend_settings::read).map_err(frontend_error);
    #[cfg(not(target_os = "linux"))]
    read_frontend()
}

pub(crate) fn read_flare() -> Result<View, String> {
    #[cfg(target_os = "linux")]
    if managed() {
        return remote::read_flare().map_err(flare_message);
    }
    flare_settings::read().map_err(flare_message)
}

pub(crate) fn patch_flare(patch: Patch) -> Result<View, String> {
    #[cfg(target_os = "linux")]
    if managed() {
        return remote::patch_flare(patch).map_err(flare_message);
    }
    flare_settings::patch(patch).map_err(flare_message)
}

pub(crate) fn reveal_psk() -> Result<Secret, String> {
    #[cfg(target_os = "linux")]
    if managed() {
        return remote::reveal_psk().map_err(flare_message);
    }
    flare_settings::reveal().map_err(flare_message)
}

fn sources_message(code: &str) -> String {
    match code {
        "config_changed" => crate::tr!(crate::keys::CONSOLE_SOURCES_CHANGED),
        "invalid_repository" => crate::tr!(crate::keys::CONSOLE_SOURCES_INVALID),
        _ => message(code),
    }
}

pub(crate) fn read_sources() -> Result<sources::View, String> {
    #[cfg(target_os = "linux")]
    if managed() {
        return remote::read_sources().map_err(sources_message);
    }
    sources::read().map_err(sources_message)
}

pub(crate) fn patch_sources(patch: sources::Patch) -> Result<sources::View, String> {
    #[cfg(target_os = "linux")]
    if managed() {
        return remote::patch_sources(patch).map_err(sources_message);
    }
    sources::patch(patch).map_err(sources_message)
}

fn frontend_error(code: &str) -> InstallError {
    match code {
        "config_changed" => {
            InstallError::UserRefused(crate::tr!(crate::keys::CONSOLE_FRONTEND_CHANGED))
        }
        "invalid_frontend" => {
            InstallError::ParameterUsage(crate::tr!(crate::keys::CONSOLE_FRONTEND_INVALID))
        }
        _ => InstallError::Preflight(message(code)),
    }
}

pub(crate) fn read_frontend() -> Result<frontend_settings::View, InstallError> {
    #[cfg(target_os = "linux")]
    if managed() {
        return remote::read_frontend().map_err(frontend_error);
    }
    frontend_settings::read().map_err(frontend_error)
}

pub(crate) fn patch_frontend(
    patch: frontend_settings::Patch,
) -> Result<frontend_settings::View, InstallError> {
    #[cfg(target_os = "linux")]
    if managed() {
        return remote::patch_frontend(patch).map_err(frontend_error);
    }
    frontend_settings::patch(patch).map_err(frontend_error)
}
