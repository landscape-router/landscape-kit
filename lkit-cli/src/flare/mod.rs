//! Landscape Terrain 协议的服务端(防失联通道),Linux only。

#[cfg(target_os = "linux")]
mod handshake;
#[cfg(target_os = "linux")]
pub(crate) mod identity;
#[cfg(target_os = "linux")]
pub(crate) mod server;
#[cfg(target_os = "linux")]
pub(crate) mod sniff;
#[cfg(target_os = "linux")]
pub(crate) mod status;
