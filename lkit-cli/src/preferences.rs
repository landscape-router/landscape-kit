//! Interactive preference writes go through the daemon once it is installed.
#[cfg(target_os = "linux")]
use crate::daemon_client::config as remote;
use crate::deployment::config::preferences::{self as local, ProxyPatch, ProxyView};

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
        "daemon_unavailable" => crate::tr!(crate::keys::CONSOLE_CONFIG_DAEMON_UNAVAILABLE),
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
