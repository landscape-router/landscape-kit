use std::path::Path;

use serde::{Deserialize, Serialize};

use super::layout;
use super::plan::{InstallError, RepositoryChoice};
use crate::i18n::Language;

mod flare_devices;
pub(crate) mod flare_settings;
pub(crate) mod frontend_settings;
pub(crate) mod preferences;
pub(crate) mod sources;
pub(crate) use flare_devices::FlareDevices;

pub(crate) const CONFIG_SCHEMA_VERSION: u64 = 1;

/// 仓库来源记录。state 不再保存来源,该类型只属于配置文件。
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct RepositorySource {
    pub kind: RepositorySourceKind,
    pub location: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RepositorySourceKind {
    Github,
    Http,
}

impl RepositorySourceKind {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Http => "http",
        }
    }
}

impl RepositorySource {
    // Validate without constructing a download client or reading proxy credentials.
    fn normalized(mut self) -> Result<Self, crate::release::repository::RepositoryError> {
        use crate::release::repository::{github, http};
        match self.kind {
            RepositorySourceKind::Github => github::validate_repository_name(&self.location)?,
            RepositorySourceKind::Http => {
                self.location = http::normalize_base_url(&self.location)?.into()
            }
        }
        Ok(self)
    }

    /// 转换为 CLI/计划层统一的仓库选择。规范化的来源可直接解析为 provider。
    pub(crate) fn to_choice(&self) -> RepositoryChoice {
        match self.kind {
            RepositorySourceKind::Github => RepositoryChoice::Github(self.location.clone()),
            RepositorySourceKind::Http => RepositoryChoice::Http(self.location.clone()),
        }
    }
}

/// 自定义前端源。schema 镜像 `[repository]`，只提供 static 资产（不要求
/// webserver 二进制）。
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct FrontendSource {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub kind: RepositorySourceKind,
    pub location: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prerelease: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_sha256: Option<String>,
}

impl FrontendSource {
    pub(crate) fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(self.id.as_str())
    }
}

fn default_auto_probe() -> bool {
    true
}

/// `[verification]` 配置段：控制非官方或未核验后端在联网操作时的按需官方对照探测。
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct VerificationSection {
    #[serde(default = "default_auto_probe")]
    pub auto_probe: bool,
}

impl Default for VerificationSection {
    fn default() -> Self {
        Self { auto_probe: true }
    }
}

/// 激活的前端源 id 常量:值 `official` 表示官方前端,与段缺失等价。
pub(crate) const FRONTEND_OFFICIAL: &str = "official";

/// `[frontend]` 配置段:登记多个前端源并选择激活项。自定义前端只影响
/// `releases/<version>/static/` 目录内容,`static.zip` 官方基线不变。
/// 段缺失、激活缺省或激活 `official` 时等价官方前端。
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub(crate) struct FrontendSection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<FrontendSource>,
}

impl FrontendSection {
    /// Compare the recorded deployment with the active selection, without resolving
    /// a moving remote tag. Reusing an alias alone does not establish a match.
    pub(crate) fn matches_deployed(&self, deployed: &super::state::FrontendState) -> bool {
        use super::state::FrontendOrigin;
        let active = self.active.as_deref().unwrap_or(FRONTEND_OFFICIAL);
        if active == FRONTEND_OFFICIAL {
            return deployed.origin == FrontendOrigin::Official;
        }
        self.sources
            .iter()
            .find(|source| source.id == active)
            .is_some_and(|source| {
                let origin = match source.kind {
                    RepositorySourceKind::Github => FrontendOrigin::Github,
                    RepositorySourceKind::Http => FrontendOrigin::Http,
                };
                deployed.origin == origin
                    && deployed.source_id.as_deref() == Some(active)
                    && deployed.location.as_ref() == Some(&source.location)
                    && (source.tag.is_none() || source.tag == deployed.resolved_tag)
                    && (source.pin_sha256.is_none() || source.pin_sha256 == deployed.asset_sha256)
            })
    }
}

/// 界面偏好 section,目前只用于语言预设。与仓库来源不同,这里的值是宽容读取:
/// 缺失、损坏或不受支持都不阻断命令。
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub(crate) struct UiSection {
    #[serde(default)]
    pub language: Option<String>,
}

fn default_device_name() -> String {
    "landscape-router".to_string()
}

fn default_ethertype() -> u16 {
    0x88B6
}

fn flare_ports<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<u16>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Ports {
        Legacy(String),
        List(Vec<u16>),
    }
    let ports = match Ports::deserialize(d)? {
        Ports::Legacy(s) => {
            landscape_terrain_proto::cli::parse_port_list(&s).map_err(serde::de::Error::custom)?
        }
        Ports::List(ports) => ports,
    };
    if !(1..=landscape_terrain_proto::protocol::v6::MAX_FORWARD_PORTS).contains(&ports.len())
        || ports.contains(&0)
    {
        return Err(serde::de::Error::custom(
            "expected 1 to 650 non-zero Flare ports",
        ));
    }
    Ok(ports)
}

pub(crate) fn default_flare_section() -> FlareSection {
    FlareSection::default()
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub(crate) struct FlareSection {
    pub enabled: bool,
    pub public_discovery: Option<bool>,
    pub psk: Option<String>,
    pub device_name: String,
    pub mac: Option<String>,
    pub devices: FlareDevices,
    pub ethertype: u16,
    #[serde(deserialize_with = "flare_ports")]
    pub forward_ports: Vec<u16>,
    pub token: Option<String>,
}

impl Default for FlareSection {
    fn default() -> Self {
        Self {
            enabled: true,
            public_discovery: None,
            psk: None,
            device_name: default_device_name(),
            mac: None,
            devices: FlareDevices::All,
            ethertype: default_ethertype(),
            forward_ports: vec![22, 6443],
            token: None,
        }
    }
}

impl FlareSection {
    pub(crate) fn should_listen(&self) -> bool {
        self.enabled
            && !matches!(&self.devices, FlareDevices::Include { names } if names.is_empty())
    }

    pub(crate) fn ports_csv(&self) -> String {
        self.forward_ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// 安装根目录顶层的用户可编辑配置文件。
#[cfg(test)]
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct ConfigFile {
    pub schema_version: u64,
    pub repository: RepositorySource,
    #[serde(default)]
    pub ui: Option<UiSection>,
    #[serde(default)]
    pub flare: Option<FlareSection>,
    #[serde(default)]
    pub frontend: Option<FrontendSection>,
    #[serde(default)]
    pub verification: Option<VerificationSection>,
}

/// 读取仓库来源配置。文件不存在时返回 `Ok(None)`,调用方按官方 GitHub 默认处理;
/// 内容损坏或不规范时返回 `CorruptedState` 并阻断命令,提示修复或删除该文件。
/// 读取时对来源做校验和规范化:HTTP 位置按 protocol v1 规则补全并校验,
/// GitHub 位置校验 `owner/repo` 格式,与 provider 构造使用同一套规则。
pub(crate) fn load_repository() -> Result<Option<RepositorySource>, InstallError> {
    let path = layout::territory_config_file();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(InstallError::Io(std::io::Error::new(
                error.kind(),
                format!("failed to read {}: {error}", path.display()),
            )));
        }
    };
    #[derive(Deserialize)]
    struct RepositoryConfigFile {
        schema_version: u64,
        repository: RepositorySource,
    }
    let config: RepositoryConfigFile = match toml::from_str(&text) {
        Ok(config) => config,
        Err(_) => {
            return Err(InstallError::CorruptedState(format!(
                "{} is not a valid config file; fix or delete it to fall back to the official GitHub default",
                path.display()
            )));
        }
    };
    if config.schema_version != CONFIG_SCHEMA_VERSION {
        return Err(InstallError::CorruptedState(format!(
            "unsupported config schema version {} in {}; fix or delete the file to fall back to the official GitHub default",
            config.schema_version,
            path.display()
        )));
    }
    config.repository.normalized().map(Some).map_err(|error| {
        InstallError::CorruptedState(format!(
            "{} contains an invalid repository source: {error}; fix or delete the file to fall back to the official GitHub default",
            path.display()
        ))
    })
}

/// 缺省来源解析策略:配置存在且有效时使用记录的来源,文件缺失时回落官方 GitHub。
/// 显式 CLI 来源由调用方直接传入,不经由此处;本函数是"配置 > 官方 GitHub"回退的
/// 唯一实现,首次安装与已安装命令共用。
pub(crate) fn resolve_default_choice() -> Result<RepositoryChoice, InstallError> {
    match load_repository()? {
        Some(source) => Ok(source.to_choice()),
        None => Ok(RepositoryChoice::Github(
            crate::release::repository::github::DEFAULT_REPOSITORY.into(),
        )),
    }
}

/// 读取 `[frontend]` 配置段并校验规范化。文件缺失时返回 `Ok(None)`（官方前端）；
/// 段损坏（TOML 解析失败、source 非法、active 指向不存在的 id）时返回
/// `CorruptedState` 并阻断需要解析前端源的命令。与 `load_repository` 同级严格:
/// 自定义前端会替换运行页面的来源,不能静默回退。
pub(crate) fn load_frontend() -> Result<Option<FrontendSection>, InstallError> {
    let path = layout::territory_config_file();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(InstallError::Io(std::io::Error::new(
                error.kind(),
                format!("failed to read {}: {error}", path.display()),
            )));
        }
    };
    frontend_from_text(&text, &path)
}

fn frontend_from_text(text: &str, path: &Path) -> Result<Option<FrontendSection>, InstallError> {
    #[derive(Deserialize)]
    struct FrontendConfigFile {
        schema_version: u64,
        #[serde(default)]
        frontend: Option<FrontendSection>,
    }
    let config: FrontendConfigFile = match toml::from_str(text) {
        Ok(config) => config,
        Err(_) => {
            return Err(InstallError::CorruptedState(format!(
                "{} is not a valid config file; fix or delete it to fall back to the official frontend",
                path.display()
            )));
        }
    };
    if config.schema_version != CONFIG_SCHEMA_VERSION {
        return Err(InstallError::CorruptedState(format!(
            "unsupported config schema version {} in {}; fix or delete the file to fall back to the official frontend",
            config.schema_version,
            path.display()
        )));
    }
    let Some(section) = config.frontend else {
        return Ok(None);
    };
    validate_frontend(&section, path)
}

fn validate_frontend(
    section: &FrontendSection,
    path: &Path,
) -> Result<Option<FrontendSection>, InstallError> {
    let mut seen = std::collections::HashSet::new();
    let mut sources = Vec::with_capacity(section.sources.len());
    for source in &section.sources {
        if source.id.is_empty() || source.id == FRONTEND_OFFICIAL || !seen.insert(source.id.clone())
        {
            return Err(InstallError::CorruptedState(format!(
                "{} contains a frontend source with a missing, reserved, or duplicate id {id:?}; fix or delete the [frontend] section to fall back to the official frontend",
                path.display(),
                id = source.id
            )));
        }
        if source.tag.is_some() && source.prerelease {
            return Err(InstallError::CorruptedState(format!(
                "{} frontend source {id:?} cannot set both tag and prerelease = true; fix or delete the [frontend] section to fall back to the official frontend",
                path.display(),
                id = source.id
            )));
        }
        if source.kind == RepositorySourceKind::Http
            && (source.tag.is_some() || source.prerelease || source.asset.is_some())
        {
            return Err(InstallError::CorruptedState(format!(
                "{} HTTP frontend source {id:?} does not support tag, prerelease, or asset fields; fix or delete the [frontend] section to fall back to the official frontend",
                path.display(),
                id = source.id
            )));
        }
        if let Some(tag) = source.tag.as_deref()
            && (tag.is_empty()
                || tag
                    .bytes()
                    .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
                || tag.contains('/'))
        {
            return Err(InstallError::CorruptedState(format!(
                "{} frontend source {id:?} has an invalid tag {tag:?}; fix or delete the [frontend] section to fall back to the official frontend",
                path.display(),
                id = source.id
            )));
        }
        if let Some(asset) = source.asset.as_deref()
            && (asset.is_empty()
                || asset == "."
                || asset == ".."
                || asset.contains('/')
                || asset.contains('\\')
                || asset.bytes().any(|b| b.is_ascii_control()))
        {
            return Err(InstallError::CorruptedState(format!(
                "{} frontend source {id:?} has an invalid asset name {asset:?}; fix or delete the [frontend] section to fall back to the official frontend",
                path.display(),
                id = source.id
            )));
        }
        if let Some(pin) = source.pin_sha256.as_deref()
            && !lkit_repository::is_valid_sha256(pin)
        {
            return Err(InstallError::CorruptedState(format!(
                "{} frontend source {id:?} has an invalid pin_sha256 {pin:?}; fix or delete the [frontend] section to fall back to the official frontend",
                path.display(),
                id = source.id
            )));
        }
        let location = RepositorySource {
            kind: source.kind,
            location: source.location.clone(),
        }
        .normalized()
        .map_err(|error| {
            InstallError::CorruptedState(format!(
                "{} contains an invalid frontend source {:?}: {error}; fix or delete the [frontend] section to fall back to the official frontend",
                path.display(),
                source.id,
            ))
        })?.location;
        sources.push(FrontendSource {
            location,
            ..source.clone()
        });
    }
    if let Some(active) = section
        .active
        .as_deref()
        .filter(|active| *active != FRONTEND_OFFICIAL)
        && !seen.contains(active)
    {
        let valid = std::iter::once(FRONTEND_OFFICIAL)
            .chain(sources.iter().map(|source| source.id.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(InstallError::CorruptedState(format!(
            "{} selects an unknown frontend source {active:?}; valid values are: {valid}; fix or delete the [frontend] section to fall back to the official frontend",
            path.display()
        )));
    }
    if sources.is_empty() {
        return Ok(None);
    }
    Ok(Some(FrontendSection {
        active: section.active.clone(),
        sources,
    }))
}

/// 读取 `[verification]` 配置段。文件缺失或段缺失时返回默认值（`auto_probe = true`）；
/// 独立解析探测策略；文件损坏或不可读时禁止自动联网。
pub(crate) fn resolve_auto_probe_lenient() -> bool {
    #[derive(Deserialize)]
    struct Settings {
        verification: Option<VerificationSection>,
    }
    let text = match std::fs::read_to_string(layout::territory_config_file()) {
        Ok(text) => text,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    toml::from_str::<Settings>(&text).is_ok_and(|s| s.verification.unwrap_or_default().auto_probe)
}

/// 计算当前 `[frontend]` 段的规范化 SHA-256 指纹，供 `frontend use` 做乐观锁并发校验。
#[cfg(test)]
pub(crate) fn frontend_section_fingerprint() -> Result<String, InstallError> {
    frontend_fingerprint(&load_frontend()?.unwrap_or_default())
}
fn frontend_fingerprint(section: &FrontendSection) -> Result<String, InstallError> {
    let json = serde_json::to_string(section)
        .map_err(|error| InstallError::Io(std::io::Error::other(error)))?;
    Ok(crate::release::artifacts::hash_str(&json))
}

/// 在 `config.lock` 内核对 `[frontend]` 段指纹未发生变化后，条件更新 `[frontend]` 段。
pub(crate) fn update_frontend_if_unchanged(
    expected_fingerprint: &str,
    update: impl FnOnce(&mut FrontendSection) -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    let _lock = config_lock()?;
    let mut section = load_frontend()?.unwrap_or_default();
    if frontend_fingerprint(&section)? != expected_fingerprint {
        return Err(InstallError::UserRefused(
            "the [frontend] section in config.toml changed while applying the frontend; re-run `lkit frontend use` to confirm the updated configuration".into(),
        ));
    }
    update(&mut section)?;
    save_frontend_locked(&section)
}

/// Both sides of the conditional write are needed if the daemon dies before commit.
#[derive(Serialize, Deserialize)]
pub(crate) struct FrontendChange {
    before: Option<FrontendSection>,
    after: FrontendSection,
}
impl FrontendChange {
    pub fn prepare(expected: &str, source: Option<&FrontendSource>) -> Result<Self, InstallError> {
        let before = load_frontend()?;
        let mut after = before.clone().unwrap_or_default();
        if frontend_fingerprint(&after)? != expected {
            return Err(InstallError::UserRefused(
                "frontend configuration changed since preview".into(),
            ));
        }
        if let Some(source) = source {
            if let Some(item) = after.sources.iter_mut().find(|s| s.id == source.id) {
                *item = source.clone();
            } else {
                after.sources.push(source.clone());
            }
        }
        after.active = source.map(|s| s.id.clone());
        let after =
            validate_frontend(&after, &layout::territory_config_file())?.unwrap_or_default();
        Ok(Self { before, after })
    }

    pub fn apply(&self) -> Result<(), InstallError> {
        let expected = frontend_fingerprint(&self.before.clone().unwrap_or_default())?;
        update_frontend_if_unchanged(&expected, |section| {
            *section = self.after.clone();
            Ok(())
        })
    }

    pub fn restore(&self) -> Result<(), InstallError> {
        let _lock = config_lock()?;
        // Never overwrite an independent edit, including one that caused the CAS to fail.
        if load_frontend()?.unwrap_or_default() != self.after {
            return Ok(());
        }
        if let Some(before) = &self.before {
            save_frontend_locked(before)
        } else {
            let mut document = editable_config()?;
            document.remove("frontend");
            atomic_write(&layout::territory_config_file(), &document.to_string())
        }
    }
}

/// 解析激活的自定义前端源。返回 `Ok(None)` 表示官方前端（段缺失、无 source 或
/// 激活 `official`）；否则返回激活的 source。段损坏时阻断报错。
pub(crate) fn resolve_active_frontend() -> Result<Option<FrontendSource>, InstallError> {
    Ok(load_frontend()?.and_then(active_frontend))
}

pub(crate) fn active_frontend_snapshot() -> Result<(String, Option<FrontendSource>), InstallError> {
    let section = load_frontend()?.unwrap_or_default();
    let fingerprint = frontend_fingerprint(&section)?;
    Ok((fingerprint, active_frontend(section)))
}

fn active_frontend(section: FrontendSection) -> Option<FrontendSource> {
    let active = section.active.as_deref().unwrap_or(FRONTEND_OFFICIAL);
    if active == FRONTEND_OFFICIAL {
        return None;
    }
    section
        .sources
        .into_iter()
        .find(|source| source.id == active)
}

/// 宽容版本:配置缺失、损坏或没有激活的自定义源时一律返回 `None`,绝不阻断。
/// 用于"只读一次配置调整核对语义"的场景(如 reconcile 的 static 身份核对放宽),
/// 配置损坏时按"未配置自定义前端"处理(保持严格核对),由用户修复配置。
pub(crate) fn resolve_active_frontend_lenient() -> Option<FrontendSource> {
    resolve_active_frontend().ok().flatten()
}

/// 读取配置预设的语言。这是**宽容读取**:文件缺失、TOML 损坏、`[ui] language`
/// 缺失或值不受支持(如 `fr`)时一律返回 `None`,由调用方回落系统 locale 或默认
/// 英语,绝不阻断命令。与 `load_repository` 的严格校验不同,语言预设是全局生效的
/// 展示偏好,不能因为配置问题影响任何命令。
pub(crate) fn load_language() -> Option<Language> {
    let path = layout::territory_config_file();
    let text = std::fs::read_to_string(&path).ok()?;
    language_from_text(&text)
}

fn language_from_text(text: &str) -> Option<Language> {
    #[derive(Deserialize)]
    struct Settings {
        ui: Option<UiSection>,
    }
    let config: Settings = toml::from_str(text).ok()?;
    config
        .ui
        .as_ref()
        .and_then(|ui| ui.language.as_deref())
        .and_then(Language::from_code)
}

/// 读取 `[flare]` 配置段。宽容读取:文件缺失、TOML 损坏或段缺失时一律返回
/// `None`,由 daemon 决定不启动 flare 服务,绝不阻断 daemon 主循环。
pub(crate) fn load_flare() -> Option<FlareSection> {
    read_flare().ok().flatten()
}

pub(crate) fn read_flare() -> Result<Option<FlareSection>, InstallError> {
    let text = match std::fs::read_to_string(layout::territory_config_file()) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(InstallError::Io(error)),
    };
    flare_from_text(&text)
}

fn flare_from_text(text: &str) -> Result<Option<FlareSection>, InstallError> {
    #[derive(Deserialize)]
    struct FlareConfig {
        flare: Option<FlareSection>,
    }
    toml::from_str::<FlareConfig>(text)
        .map(|c| c.flare)
        .map_err(|_| InstallError::CorruptedState("invalid flare configuration".into()))
}

/// flare psk 的最小长度。服务端对短于 12 字符的 psk 只告警,供给路径(安装、
/// `lkit flare setup`)直接拒绝,保证恢复通道有足够的离线猜测成本。
pub(crate) const FLARE_PSK_MIN_LENGTH: usize = 12;

/// 把 `[flare]` 段写回 `config.toml`。与 `write_language` 相同的定点写语义:
/// 用 `toml_edit` 保留注释、未知 section/字段与原有顺序;`None` 字段从段中
/// 移除,`Some` 字段全部写入;写回经 tmp + rename 原子完成,权限 0600
/// (文件含 psk 明文)。
///
/// 文件缺失时创建带默认仓库来源与 `[flare]` 的最小配置(与"文件缺失"的默认
/// 回退语义一致,默认仓库来源与内置缺省相同);TOML 损坏时返回错误且不改动
/// 原文件。
#[cfg(test)]
pub(crate) fn save_flare(section: &FlareSection) -> Result<(), InstallError> {
    update_flare(|current| *current = section.clone()).map(|_| ())
}

/// Apply a field-level edit to the latest section while holding the configuration lock.
pub(crate) fn update_flare(
    update: impl FnOnce(&mut FlareSection),
) -> Result<FlareSection, InstallError> {
    let _lock = config_lock()?;
    let mut section = read_flare()?.unwrap_or_else(default_flare_section);
    update(&mut section);
    save_flare_locked(&section)?;
    Ok(section)
}

fn save_flare_locked(section: &FlareSection) -> Result<(), InstallError> {
    let path = layout::territory_config_file();
    let mut document = editable_config()?;
    match document.get_mut("flare") {
        Some(item) if !item.is_table() => {
            let table = std::mem::take(item).into_table().unwrap_or_default();
            *item = toml_edit::Item::Table(table);
        }
        None => {
            document["flare"] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        _ => {}
    }
    let flare = document["flare"]
        .as_table_mut()
        .expect("flare is a table after normalization");
    if let Some(public) = section.public_discovery {
        flare["public_discovery"] = toml_edit::value(public);
    } else {
        flare.remove("public_discovery");
    }
    set_optional_string(&mut *flare, "psk", section.psk.as_deref());
    // 缺省字段不写入:缺失时由 serde 默认值补齐,与"段内未配置"语义一致。
    if section.device_name != default_device_name() {
        set_string(&mut *flare, "device_name", &section.device_name);
    } else {
        flare.remove("device_name");
    }
    set_optional_string(&mut *flare, "mac", section.mac.as_deref());
    flare["enabled"] = toml_edit::value(section.enabled);
    // A scalar key can carry whitespace before '=' which would leak into the table header.
    if !flare.get("devices").is_some_and(toml_edit::Item::is_table) {
        flare.remove("devices");
        flare.insert("devices", toml_edit::Item::Table(toml_edit::Table::new()));
    }
    let devices = flare["devices"]
        .as_table_mut()
        .expect("normalized device table");
    devices["mode"] = toml_edit::value(section.devices.mode());
    if section.devices != FlareDevices::All {
        let names: toml_edit::Array = section.devices.names().iter().map(String::as_str).collect();
        devices["names"] = toml_edit::value(names);
    } else {
        devices.remove("names");
    }
    if section.ethertype != default_ethertype() {
        flare["ethertype"] = toml_edit::value(i64::from(section.ethertype));
    } else {
        flare.remove("ethertype");
    }
    let ports: toml_edit::Array = section
        .forward_ports
        .iter()
        .copied()
        .map(i64::from)
        .collect();
    flare["forward_ports"] = toml_edit::value(ports);
    set_optional_string(&mut *flare, "token", section.token.as_deref());
    atomic_write(&path, &document.to_string())
}

/// 把 `[frontend]` 段写回 `config.toml`。与 `save_flare` 相同的定点写语义:
/// 用 `toml_edit` 保留注释、未知 section/字段与原有顺序;写回经 tmp + rename
/// 原子完成。文件缺失时创建带默认仓库来源的最小配置;TOML 损坏时返回错误且
/// 不改动原文件。
#[cfg(test)]
pub(crate) fn save_frontend(section: &FrontendSection) -> Result<(), InstallError> {
    update_frontend(|current| {
        *current = section.clone();
        Ok(())
    })
}

#[cfg(test)]
pub(crate) fn update_frontend(
    update: impl FnOnce(&mut FrontendSection) -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    let _lock = config_lock()?;
    let mut section = load_frontend()?.unwrap_or_default();
    update(&mut section)?;
    save_frontend_locked(&section)
}

fn save_frontend_locked(section: &FrontendSection) -> Result<(), InstallError> {
    let mut document = editable_config()?;
    set_frontend_section(&mut document, section);
    atomic_write(&layout::territory_config_file(), &document.to_string())
}

/// Read proxy settings independently of repository selection (including --repository).
pub(crate) fn load_proxy() -> Result<crate::proxy::ProxySection, String> {
    let text = match std::fs::read_to_string(layout::territory_config_file()) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(e.to_string()),
    };
    proxy_from_text(&text)
}

fn proxy_from_text(text: &str) -> Result<crate::proxy::ProxySection, String> {
    #[derive(Deserialize)]
    struct Settings {
        proxy: Option<crate::proxy::ProxySection>,
    }
    // TOML diagnostics may include credentials from the offending line.
    let settings: Settings =
        toml::from_str(text).map_err(|_| crate::tr!(crate::keys::CONSOLE_PROXY_INVALID_CONFIG))?;
    Ok(settings.proxy.unwrap_or_default())
}

#[cfg(test)]
pub(crate) fn save_proxy(section: &crate::proxy::ProxySection) -> Result<(), String> {
    section.rules()?;
    let _lock = config_lock().map_err(|e| e.to_string())?;
    let document = editable_config().map_err(|e| e.to_string())?;
    write_proxy_document(document, section)
}

fn write_proxy_document(
    mut document: toml_edit::DocumentMut,
    section: &crate::proxy::ProxySection,
) -> Result<(), String> {
    let item = document
        .entry("proxy")
        .or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
    let table = item
        .as_table_like_mut()
        .ok_or_else(|| crate::tr!(crate::keys::CONSOLE_PROXY_INVALID_CONFIG))?;
    table.insert("mode", toml_edit::value(section.mode.key()));
    for (key, value) in [
        ("all", &section.all),
        ("https", &section.https),
        ("http", &section.http),
    ] {
        if let Some(value) = value {
            // Keep comments and quoting on endpoints outside this edit.
            if table.get(key).and_then(toml_edit::Item::as_str) != Some(value.as_str()) {
                table.insert(key, toml_edit::value(value));
            }
        } else {
            table.remove(key);
        }
    }
    if section.no_proxy.is_empty() {
        table.remove("no_proxy");
    } else {
        let entries: toml_edit::Array = section.no_proxy.iter().map(String::as_str).collect();
        table.insert("no_proxy", toml_edit::value(entries));
    }
    atomic_write(&layout::territory_config_file(), &document.to_string()).map_err(|e| e.to_string())
}

fn editable_config() -> Result<toml_edit::DocumentMut, InstallError> {
    let path = layout::territory_config_file();
    let document = match std::fs::read_to_string(&path) {
        Ok(text) => text.parse::<toml_edit::DocumentMut>().map_err(|_| {
            InstallError::CorruptedState(format!(
                "{} is not a valid config file, fix it before saving",
                path.display()
            ))
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut document = toml_edit::DocumentMut::new();
            document["schema_version"] = toml_edit::value(1i64);
            let mut repository = toml_edit::Table::new();
            repository["kind"] = toml_edit::value("github");
            repository["location"] =
                toml_edit::value(crate::release::repository::github::DEFAULT_REPOSITORY);
            document["repository"] = toml_edit::Item::Table(repository);
            document
        }
        Err(error) => {
            return Err(InstallError::Io(std::io::Error::new(
                error.kind(),
                format!("failed to read {}: {error}", path.display()),
            )));
        }
    };
    Ok(document)
}

fn frontend_source_table(source: &FrontendSource) -> toml_edit::Table {
    let mut item = toml_edit::Table::new();
    item["id"] = toml_edit::value(source.id.clone());
    if let Some(name) = source.name.as_deref() {
        item["name"] = toml_edit::value(name);
    }
    item["kind"] = toml_edit::value(source.kind.key());
    item["location"] = toml_edit::value(source.location.clone());
    if let Some(tag) = source.tag.as_deref() {
        item["tag"] = toml_edit::value(tag);
    }
    if source.prerelease {
        item["prerelease"] = toml_edit::value(true);
    }
    if let Some(asset) = source.asset.as_deref() {
        item["asset"] = toml_edit::value(asset);
    }
    if let Some(pin) = source.pin_sha256.as_deref() {
        item["pin_sha256"] = toml_edit::value(pin);
    }
    item
}

fn set_frontend_section(document: &mut toml_edit::DocumentMut, section: &FrontendSection) {
    let mut table = toml_edit::Table::new();
    if let Some(active) = section.active.as_deref() {
        table["active"] = toml_edit::value(active);
    }
    if !section.sources.is_empty() {
        let mut array = toml_edit::ArrayOfTables::new();
        for source in &section.sources {
            array.push(frontend_source_table(source));
        }
        table["sources"] = toml_edit::Item::ArrayOfTables(array);
    }
    document["frontend"] = toml_edit::Item::Table(table);
}

fn set_string(table: &mut toml_edit::Table, key: &str, value: &str) {
    table[key] = toml_edit::value(value);
}

fn set_optional_string(table: &mut toml_edit::Table, key: &str, value: Option<&str>) {
    match value {
        Some(value) => set_string(table, key, value),
        None => {
            table.remove(key);
        }
    }
}

/// 把语言预设写回 `config.toml` 的 `[ui] language`。只有交互控制台按 `L` 切换语言时
/// 调用,CLI 命令只读不写回。用 `toml_edit` 定点修改,保留注释、未知 section/字段与
/// 原有顺序;写回经 tmp + rename 原子完成,并发读方只会看到旧或新文件,不会撕裂。
/// 配置锁覆盖读取与写回；语言切换不会覆盖其他会话写入的配置段，无需安装锁。
///
/// 文件缺失时创建带默认仓库来源与 `[ui] language` 的最小配置,与"文件缺失"的默认
/// 回退语义一致;TOML 损坏时返回错误且不改动原文件,会话内切换仍然生效。
pub(crate) fn write_language(language: Language) -> Result<(), InstallError> {
    let _lock = config_lock()?;
    let path = layout::territory_config_file();
    let mut document = editable_config()?;
    let ui = document
        .entry("ui")
        .or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
    if !ui.is_table_like() {
        *ui = toml_edit::Item::Table(toml_edit::Table::new());
    }
    ui["language"] = toml_edit::value(language.code());
    atomic_write(&path, &document.to_string())
}

/// Independent of install.lock: serializes UI, CLI and daemon configuration edits.
pub(crate) fn config_lock() -> Result<std::fs::File, InstallError> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let run_dir = layout::territory_run_dir();
    std::fs::create_dir_all(&run_dir).map_err(InstallError::Io)?;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(run_dir.join("config.lock"))
        .map_err(InstallError::Io)?;
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(file);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(InstallError::Io(error));
        }
    }
}

/// Write a unique private temporary file, sync, then atomically replace the config.
fn atomic_write(path: &Path, content: &str) -> Result<(), InstallError> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let run_dir = layout::territory_run_dir();
    std::fs::create_dir_all(&run_dir).map_err(InstallError::Io)?;
    let tmp = run_dir.join(format!("config.{}.tmp", uuid::Uuid::now_v7()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(InstallError::Io)?;
    if let Err(error) = file.write_all(content.as_bytes()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(InstallError::Io(error));
    }
    if let Err(error) = file.sync_all() {
        let _ = std::fs::remove_file(&tmp);
        return Err(InstallError::Io(error));
    }
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(InstallError::Io(error));
    }
    std::fs::File::open(path.parent().expect("config has a parent"))
        .and_then(|parent| parent.sync_all())
        .map_err(InstallError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployment::layout;

    #[test]
    fn concurrent_field_edits_preserve_other_sections_and_complete_files() {
        use std::sync::{Arc, Barrier};
        let (_guard, territory) = setup("concurrent-config");
        write_language(Language::En).unwrap();
        let barrier = Arc::new(Barrier::new(4));
        std::thread::scope(|scope| {
            for worker in 0..4 {
                let barrier = barrier.clone();
                let config = territory.join("config.toml");
                scope.spawn(move || {
                    barrier.wait();
                    for index in 0..20 {
                        match worker {
                            0 => write_language(Language::Zh).unwrap(),
                            1 => {
                                update_flare(|section| {
                                    section.psk = Some(format!("recovery-secret-{index}"))
                                })
                                .unwrap();
                            }
                            2 => {
                                update_flare(|section| {
                                    section.devices = format!("eth{index}").parse().unwrap()
                                })
                                .unwrap();
                            }
                            _ => update_frontend(|section| {
                                section.sources.push(FrontendSource {
                                    id: format!("source{index}"),
                                    name: None,
                                    kind: RepositorySourceKind::Github,
                                    location: "example/frontend".into(),
                                    tag: None,
                                    prerelease: false,
                                    asset: None,
                                    pin_sha256: None,
                                });
                                Ok(())
                            })
                            .unwrap(),
                        }
                        let text = std::fs::read_to_string(&config).unwrap();
                        let _: ConfigFile = toml::from_str(&text)
                            .expect("readers must see a complete configuration");
                    }
                });
            }
        });
        assert_eq!(load_language(), Some(Language::Zh));
        let flare = load_flare().unwrap();
        assert_eq!(flare.psk.as_deref(), Some("recovery-secret-19"));
        assert_eq!(flare.devices.names(), ["eth19"]);
        assert_eq!(load_frontend().unwrap().unwrap().sources.len(), 20);
        assert!(
            std::fs::read_dir(territory.join("run"))
                .unwrap()
                .all(|entry| {
                    entry
                        .unwrap()
                        .path()
                        .extension()
                        .is_none_or(|ext| ext != "tmp")
                })
        );
        std::fs::remove_dir_all(territory.parent().unwrap()).unwrap();
    }

    #[test]
    fn concurrent_frontend_additions_are_not_lost() {
        let (_guard, territory) = setup("concurrent-frontends");
        std::thread::scope(|scope| {
            for id in 0..12 {
                scope.spawn(move || {
                    update_frontend(|section| {
                        section.sources.push(FrontendSource {
                            id: format!("source{id}"),
                            name: None,
                            kind: RepositorySourceKind::Github,
                            location: "example/frontend".into(),
                            tag: None,
                            prerelease: false,
                            asset: None,
                            pin_sha256: None,
                        });
                        Ok(())
                    })
                    .unwrap()
                });
            }
        });
        assert_eq!(load_frontend().unwrap().unwrap().sources.len(), 12);
        std::fs::remove_dir_all(territory.parent().unwrap()).unwrap();
    }

    /// 建立隔离测试现场:返回 (守卫, 地盘)。
    fn setup(name: &str) -> (layout::TerritoryOverride, std::path::PathBuf) {
        let temp =
            std::env::temp_dir().join(format!("lkit-config-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).unwrap();
        let territory = temp.join("territory");
        std::fs::create_dir_all(&territory).unwrap();
        let guard = layout::test_territory(&territory);
        (guard, territory)
    }

    #[test]
    fn load_flare_is_independent_of_repository_schema() {
        let (_guard, territory) = setup("flare-independent");
        for prefix in [
            "",
            "[repository]\n",
            "schema_version = 999\n[repository]\nkind = 42\n",
        ] {
            let text = format!("{prefix}\n[flare]\npsk = \"existing-recovery-secret\"\n");
            std::fs::write(layout::territory_config_file(), &text).unwrap();
            assert_eq!(
                load_flare().unwrap().psk.as_deref(),
                Some("existing-recovery-secret")
            );
            assert_eq!(
                std::fs::read_to_string(layout::territory_config_file()).unwrap(),
                text
            );
        }
        std::fs::write(layout::territory_config_file(), "[flare]\npsk = 123\n").unwrap();
        assert!(load_flare().is_none());
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    fn github_source() -> RepositorySource {
        RepositorySource {
            kind: RepositorySourceKind::Github,
            location: "ThisSeanZhang/landscape".into(),
        }
    }

    #[test]
    fn missing_config_returns_none() {
        let (_guard, territory) = setup("missing");
        assert!(load_repository().unwrap().is_none());
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn parses_valid_github_config() {
        let (_guard, territory) = setup("github");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"
"#,
        )
        .unwrap();
        assert_eq!(load_repository().unwrap().unwrap(), github_source());
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn parses_and_normalizes_http_config() {
        let (_guard, territory) = setup("http");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "http"
location = "https://repo.example.com/landscape"
"#,
        )
        .unwrap();
        assert_eq!(
            load_repository().unwrap().unwrap(),
            RepositorySource {
                kind: RepositorySourceKind::Http,
                location: "https://repo.example.com/landscape/".into(),
            }
        );
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn rejects_corrupted_config() {
        let (_guard, territory) = setup("corrupt");
        std::fs::write(territory.join("config.toml"), b"not toml [[[").unwrap();
        let error = load_repository().unwrap_err();
        assert!(matches!(error, InstallError::CorruptedState(_)));
        assert_eq!(error.management_exit_code(), 1);
        std::fs::write(
            territory.join("config.toml"),
            b"schema_version = 2\n[repository]\nkind = \"github\"\nlocation = \"x\"\n",
        )
        .unwrap();
        assert!(matches!(
            load_repository(),
            Err(InstallError::CorruptedState(_))
        ));
        std::fs::write(
            territory.join("config.toml"),
            b"schema_version = 1\n[repository]\nkind = \"mirror\"\nlocation = \"x\"\n",
        )
        .unwrap();
        assert!(matches!(
            load_repository(),
            Err(InstallError::CorruptedState(_))
        ));
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn rejects_unsafe_or_malformed_http_config() {
        let (_guard, territory) = setup("unsafe");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "http"
location = "http://example.com/repository"
"#,
        )
        .unwrap();
        assert!(matches!(
            load_repository(),
            Err(InstallError::CorruptedState(_))
        ));
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "http"
location = "https://example.com/repo?x=1"
"#,
        )
        .unwrap();
        assert!(matches!(
            load_repository(),
            Err(InstallError::CorruptedState(_))
        ));
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "http"
location = "not a url"
"#,
        )
        .unwrap();
        assert!(matches!(
            load_repository(),
            Err(InstallError::CorruptedState(_))
        ));
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn rejects_malformed_github_config() {
        let (_guard, territory) = setup("github-bad");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "not-owner-repo"
"#,
        )
        .unwrap();
        assert!(matches!(
            load_repository(),
            Err(InstallError::CorruptedState(_))
        ));
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn ignores_unknown_sections_and_fields() {
        let (_guard, territory) = setup("unknown");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[future]
key = "value"
"#,
        )
        .unwrap();
        assert_eq!(load_repository().unwrap().unwrap(), github_source());
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn default_choice_falls_back_to_official_github_without_config() {
        let (_guard, territory) = setup("default-missing");
        assert_eq!(
            resolve_default_choice().unwrap(),
            RepositoryChoice::Github("ThisSeanZhang/landscape".into())
        );
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn default_choice_uses_recorded_source_when_config_present() {
        let (_guard, territory) = setup("default-recorded");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "http"
location = "https://repo.example.com/landscape"
"#,
        )
        .unwrap();
        assert_eq!(
            resolve_default_choice().unwrap(),
            RepositoryChoice::Http("https://repo.example.com/landscape/".into())
        );
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn default_choice_blocks_on_corrupted_config() {
        let (_guard, territory) = setup("default-corrupt");
        std::fs::write(territory.join("config.toml"), b"not toml [[[").unwrap();
        assert!(matches!(
            resolve_default_choice(),
            Err(InstallError::CorruptedState(_))
        ));
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn converts_source_to_repository_choice() {
        assert_eq!(
            github_source().to_choice(),
            RepositoryChoice::Github("ThisSeanZhang/landscape".into())
        );
        assert_eq!(
            RepositorySource {
                kind: RepositorySourceKind::Github,
                location: "Another/landscape".into(),
            }
            .to_choice(),
            RepositoryChoice::Github("Another/landscape".into()),
            "non-default github location must survive the conversion"
        );
        assert_eq!(
            RepositorySource {
                kind: RepositorySourceKind::Http,
                location: "https://repo.example.com/landscape/".into(),
            }
            .to_choice(),
            RepositoryChoice::Http("https://repo.example.com/landscape/".into())
        );
    }

    #[test]
    fn missing_config_has_no_frontend() {
        let (_guard, territory) = setup("frontend-missing");
        assert!(load_frontend().unwrap().is_none());
        assert!(resolve_active_frontend().unwrap().is_none());
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn parses_frontend_sources_and_active() {
        let (_guard, territory) = setup("frontend-valid");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[frontend]
active = "community"

[[frontend.sources]]
id = "community"
name = "community-ui"
kind = "http"
location = "https://frontend.example.com/ui"

[[frontend.sources]]
id = "dark"
kind = "github"
location = "someone/dark-ui"
"#,
        )
        .unwrap();
        let section = load_frontend().unwrap().unwrap();
        assert_eq!(section.active.as_deref(), Some("community"));
        assert_eq!(section.sources.len(), 2);
        assert_eq!(section.sources[0].kind, RepositorySourceKind::Http);
        assert_eq!(
            section.sources[0].location,
            "https://frontend.example.com/ui/"
        );
        assert_eq!(section.sources[1].kind, RepositorySourceKind::Github);
        let active = resolve_active_frontend().unwrap().unwrap();
        assert_eq!(active.id, "community");
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn active_official_or_missing_is_the_official_frontend() {
        let (_guard, territory) = setup("frontend-official");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[frontend]
active = "official"

[[frontend.sources]]
id = "community"
kind = "http"
location = "https://frontend.example.com/ui/"
"#,
        )
        .unwrap();
        assert!(resolve_active_frontend().unwrap().is_none());

        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[[frontend.sources]]
id = "community"
kind = "http"
location = "https://frontend.example.com/ui/"
"#,
        )
        .unwrap();
        assert!(
            resolve_active_frontend().unwrap().is_none(),
            "no active = official"
        );
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn blocks_unknown_active_frontend_id() {
        let (_guard, territory) = setup("frontend-active-unknown");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[frontend]
active = "missing"

[[frontend.sources]]
id = "community"
kind = "http"
location = "https://frontend.example.com/ui/"
"#,
        )
        .unwrap();
        let error = resolve_active_frontend().unwrap_err();
        assert!(matches!(error, InstallError::CorruptedState(_)));
        assert!(error.to_string().contains("community"));
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn blocks_duplicate_or_invalid_frontend_sources() {
        let (_guard, territory) = setup("frontend-invalid");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[[frontend.sources]]
id = "dup"
kind = "http"
location = "https://a.example.com/ui/"

[[frontend.sources]]
id = "dup"
kind = "http"
location = "https://b.example.com/ui/"
"#,
        )
        .unwrap();
        assert!(matches!(
            resolve_active_frontend(),
            Err(InstallError::CorruptedState(_))
        ));

        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[[frontend.sources]]
id = "bad"
kind = "http"
location = "http://insecure.example.com/ui/"
"#,
        )
        .unwrap();
        assert!(matches!(
            resolve_active_frontend(),
            Err(InstallError::CorruptedState(_))
        ));
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn save_frontend_round_trips_and_preserves_unknown_sections() {
        let (_guard, territory) = setup("frontend-save");
        std::fs::write(
            territory.join("config.toml"),
            br#"# user comment
schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[future]
key = "value"
"#,
        )
        .unwrap();
        let section = FrontendSection {
            active: Some("community".into()),
            sources: vec![FrontendSource {
                id: "community".into(),
                name: Some("community-ui".into()),
                kind: RepositorySourceKind::Http,
                location: "https://frontend.example.com/ui/".into(),
                tag: None,
                prerelease: false,
                asset: None,
                pin_sha256: None,
            }],
        };
        save_frontend(&section).unwrap();
        let text = std::fs::read_to_string(territory.join("config.toml")).unwrap();
        assert!(text.contains("# user comment"), "comments must survive");
        assert!(text.contains("[future]"), "unknown sections must survive");
        assert!(text.contains("active = \"community\""));
        assert!(text.contains("[[frontend.sources]]"));
        assert!(text.contains("id = \"community\""));
        assert!(text.contains("kind = \"http\""));
        assert_eq!(load_frontend().unwrap().unwrap(), section);
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn save_frontend_creates_a_minimal_config_on_missing_file() {
        use std::os::unix::fs::MetadataExt;

        let (_guard, territory) = setup("frontend-save-missing");
        let section = FrontendSection {
            active: None,
            sources: vec![FrontendSource {
                id: "community".into(),
                name: None,
                kind: RepositorySourceKind::Github,
                location: "someone/dark-ui".into(),
                tag: None,
                prerelease: false,
                asset: None,
                pin_sha256: None,
            }],
        };
        save_frontend(&section).unwrap();
        assert_eq!(load_frontend().unwrap().unwrap(), section);
        assert_eq!(
            load_repository().unwrap().unwrap(),
            github_source(),
            "the created config must keep the default repository semantics"
        );
        let metadata = std::fs::metadata(territory.join("config.toml")).unwrap();
        assert_eq!(metadata.mode() & 0o077, 0, "config must be root-only");
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn save_frontend_refuses_corrupt_config_without_modifying_it() {
        let (_guard, territory) = setup("frontend-save-corrupt");
        std::fs::write(territory.join("config.toml"), b"not toml [[[").unwrap();
        assert!(matches!(
            save_frontend(&FrontendSection::default()),
            Err(InstallError::CorruptedState(_))
        ));
        assert_eq!(
            std::fs::read_to_string(territory.join("config.toml")).unwrap(),
            "not toml [[[",
            "a corrupt config must be left untouched"
        );
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn loads_configured_language() {
        let (_guard, territory) = setup("lang-valid");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[ui]
language = "zh"
"#,
        )
        .unwrap();
        assert_eq!(load_language(), Some(Language::Zh));

        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[ui]
language = "en"
"#,
        )
        .unwrap();
        assert_eq!(load_language(), Some(Language::En));
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn missing_config_has_no_language_preset() {
        let (_guard, territory) = setup("lang-missing");
        assert_eq!(load_language(), None);
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn ignores_unsupported_language_values() {
        let (_guard, territory) = setup("lang-unsupported");
        for language in ["fr", "zh-CN", "42", ""] {
            std::fs::write(
                territory.join("config.toml"),
                format!(
                    "schema_version = 1\n\n[repository]\nkind = \"github\"\nlocation = \"ThisSeanZhang/landscape\"\n\n[ui]\nlanguage = \"{language}\"\n"
                ),
            )
            .unwrap();
            assert_eq!(
                load_language(),
                None,
                "unsupported language {language:?} must be ignored"
            );
        }

        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[ui]
language = "ZH"
"#,
        )
        .unwrap();
        assert_eq!(
            load_language(),
            Some(Language::Zh),
            "case must be normalized like --lang"
        );
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn ignores_missing_ui_section_and_corrupt_config_for_language() {
        let (_guard, territory) = setup("lang-tolerant");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"
"#,
        )
        .unwrap();
        assert_eq!(load_language(), None, "no [ui] section");

        std::fs::write(territory.join("config.toml"), b"not toml [[[").unwrap();
        assert_eq!(
            load_language(),
            None,
            "corrupt config must not block language resolution"
        );

        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[ui]
language = 42
"#,
        )
        .unwrap();
        assert_eq!(
            load_language(),
            None,
            "wrong field type must be ignored for language"
        );
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn write_language_creates_a_minimal_config_on_missing_file() {
        use std::os::unix::fs::MetadataExt;

        let (_guard, territory) = setup("write-missing");
        write_language(Language::Zh).unwrap();
        assert_eq!(load_language(), Some(Language::Zh));
        assert_eq!(
            load_repository().unwrap().unwrap(),
            github_source(),
            "the created config must keep the default repository semantics"
        );
        let path = territory.join("config.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[ui]"));
        assert!(text.contains("language = \"zh\""));
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(metadata.mode() & 0o077, 0, "config must be root-only");
        assert!(
            !territory.join("run/config.toml.tmp").exists(),
            "the atomic write must not leave a temp file behind"
        );
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn write_language_updates_the_existing_preset() {
        let (_guard, territory) = setup("write-update");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[ui]
language = "en"
"#,
        )
        .unwrap();
        write_language(Language::Zh).unwrap();
        assert_eq!(load_language(), Some(Language::Zh));
        write_language(Language::En).unwrap();
        assert_eq!(load_language(), Some(Language::En));
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn write_language_preserves_unknown_sections_comments_and_order() {
        let (_guard, territory) = setup("write-preserve");
        std::fs::write(
            territory.join("config.toml"),
            br#"# user comment
schema_version = 1

[repository]
kind = "http"
location = "https://repo.example.com/landscape/"

[future]
key = "value"

[ui]
language = "en"
"#,
        )
        .unwrap();
        write_language(Language::Zh).unwrap();
        let text = std::fs::read_to_string(territory.join("config.toml")).unwrap();
        assert!(text.contains("# user comment"), "comments must survive");
        assert!(text.contains("[future]"), "unknown sections must survive");
        assert!(text.contains("key = \"value\""));
        assert!(text.contains("https://repo.example.com/landscape/"));
        assert!(text.contains("language = \"zh\""));
        assert_eq!(load_language(), Some(Language::Zh));
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn write_language_adds_a_missing_ui_section() {
        let (_guard, territory) = setup("write-ui-missing");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"
"#,
        )
        .unwrap();
        write_language(Language::Zh).unwrap();
        assert_eq!(load_language(), Some(Language::Zh));
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn write_language_replaces_a_non_table_ui_value() {
        let (_guard, territory) = setup("write-ui-scalar");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

ui = 42
"#,
        )
        .unwrap();
        write_language(Language::Zh).unwrap();
        assert_eq!(load_language(), Some(Language::Zh));
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn write_language_refuses_corrupt_config_without_modifying_it() {
        let (_guard, territory) = setup("write-corrupt");
        std::fs::write(territory.join("config.toml"), b"not toml [[[").unwrap();
        assert!(matches!(
            write_language(Language::Zh),
            Err(InstallError::CorruptedState(_))
        ));
        assert_eq!(
            std::fs::read_to_string(territory.join("config.toml")).unwrap(),
            "not toml [[[",
            "a corrupt config must be left untouched"
        );
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn flare_devices_migrate_legacy_strings_and_round_trip_structured_policies() {
        let (_guard, territory) = setup("devices-roundtrip");
        let path = territory.join("config.toml");
        std::fs::write(
            &path,
            r#"[flare]
devices = " eth1,eth0,eth1 "
forward_ports = "22,8443"
token = "keep-me"
"#,
        )
        .unwrap();
        let loaded = read_flare().unwrap().unwrap();
        assert_eq!(loaded.devices.mode(), "include");
        assert_eq!(loaded.devices.names(), ["eth0", "eth1"]);
        assert_eq!(loaded.forward_ports, [22, 8443]);
        save_flare(&loaded).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("forward_ports = [22, 8443]"));
        assert!(saved.contains("[flare.devices]"));
        assert_eq!(read_flare().unwrap(), Some(loaded));
        let list: FlareSection = toml::from_str("devices = ['eth1', 'eth0', 'eth1']").unwrap();
        assert_eq!(list.devices, "eth0,eth1".parse().unwrap());
        for policy in [FlareDevices::exclude("wan0").unwrap(), FlareDevices::All] {
            update_flare(|s| s.devices = policy.clone()).unwrap();
            let section = read_flare().unwrap().unwrap();
            assert_eq!(section.devices, policy);
            assert_eq!(section.token.as_deref(), Some("keep-me"));
        }
        std::fs::remove_dir_all(territory.parent().unwrap()).unwrap();
    }

    #[test]
    fn flare_empty_selection_is_distinct_from_all_and_invalid_input() {
        for input in [
            "",
            "devices = 'any'",
            "devices = []",
            "[devices]\nmode = 'all'",
            "[devices]\nmode = 'exclude'\nnames = []",
        ] {
            let section: FlareSection = toml::from_str(input).unwrap();
            assert!(section.should_listen());
            assert!(section.devices.matches("wan0"));
        }
        for input in ["enabled = false", "[devices]\nmode = 'include'\nnames = []"] {
            assert!(
                !toml::from_str::<FlareSection>(input)
                    .unwrap()
                    .should_listen()
            );
        }
        for input in [
            "devices = 'any,eth0'",
            "devices = ['any']",
            "devices = ['']",
            "devices = ''",
            "forward_ports = [0]",
            "forward_ports = []",
            "forward_ports = [65536]",
            "[devices]\nmode = 'include'",
            "[devices]\nmode = 'exclude'\nnames = ['any']",
            "[devices]\nmode = 'all'\nnames = []",
            "[devices]\nmode = 'include'\nnames = ['bad name']",
            "[devices]\nmode = 'unknown'",
        ] {
            assert!(toml::from_str::<FlareSection>(input).is_err(), "{input}");
        }
    }

    #[test]
    fn save_flare_creates_a_minimal_config_on_missing_file() {
        use std::os::unix::fs::MetadataExt;

        let (_guard, territory) = setup("flare-missing");
        let section = FlareSection {
            psk: Some("a-very-long-recovery-secret".into()),
            ..default_flare_section()
        };
        save_flare(&section).unwrap();
        assert_eq!(load_flare().unwrap(), section);
        assert_eq!(
            load_repository().unwrap().unwrap(),
            github_source(),
            "the created config must keep the default repository semantics"
        );
        let path = territory.join("config.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[flare]"));
        assert!(text.contains("psk = \"a-very-long-recovery-secret\""));
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(
            metadata.mode() & 0o077,
            0,
            "config with a psk must be root-only"
        );
        assert!(
            !territory.join("run/config.toml.tmp").exists(),
            "the atomic write must not leave a temp file behind"
        );
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn save_flare_preserves_unknown_sections_and_replaces_the_old_section() {
        let (_guard, territory) = setup("flare-preserve");
        std::fs::write(
            territory.join("config.toml"),
            br#"# user comment
schema_version = 1

[repository]
kind = "http"
location = "https://repo.example.com/landscape/"

[future]
key = "value"

[flare]
psk = "old-psk-value"
devices = "eth0"
"#,
        )
        .unwrap();
        let section = FlareSection {
            public_discovery: None,
            psk: Some("new-psk-value".into()),
            device_name: "landscape-router".into(),
            mac: None,
            enabled: true,
            devices: "eth1".parse().unwrap(),
            ethertype: 0x88B6,
            forward_ports: vec![22, 6443],
            token: None,
        };
        save_flare(&section).unwrap();
        let text = std::fs::read_to_string(territory.join("config.toml")).unwrap();
        assert!(text.contains("# user comment"), "comments must survive");
        assert!(text.contains("[future]"), "unknown sections must survive");
        assert!(text.contains("key = \"value\""));
        assert!(text.contains("psk = \"new-psk-value\""));
        assert!(text.contains("[flare.devices]"));
        assert!(text.contains("names = [\"eth1\"]"));
        assert!(!text.contains("old-psk-value"));
        assert_eq!(load_flare().unwrap(), section);
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn save_flare_drops_none_fields_and_default_values_from_the_section() {
        let (_guard, territory) = setup("flare-drop-none");
        std::fs::write(
            territory.join("config.toml"),
            br#"schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[flare]
psk = "a-long-recovery-secret"
token = "old-token"
"#,
        )
        .unwrap();
        save_flare(&FlareSection {
            psk: Some("another-long-secret".into()),
            ..default_flare_section()
        })
        .unwrap();
        let text = std::fs::read_to_string(territory.join("config.toml")).unwrap();
        assert!(!text.contains("token"), "None fields must be removed");
        assert!(
            !text.contains("device_name"),
            "default-valued fields must not be written"
        );
        assert_eq!(
            load_flare().unwrap(),
            FlareSection {
                psk: Some("another-long-secret".into()),
                ..default_flare_section()
            }
        );
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn save_flare_refuses_corrupt_config_without_modifying_it() {
        let (_guard, territory) = setup("flare-corrupt");
        std::fs::write(territory.join("config.toml"), b"not toml [[[").unwrap();
        assert!(matches!(
            save_flare(&FlareSection::default()),
            Err(InstallError::CorruptedState(_))
        ));
        assert_eq!(
            std::fs::read_to_string(territory.join("config.toml")).unwrap(),
            "not toml [[[",
            "a corrupt config must be left untouched"
        );
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn proxy_preserves_configuration_and_validates_before_writing() {
        use crate::proxy::ProxyMode;
        use std::os::unix::fs::PermissionsExt;
        let (_guard, dir) = setup("proxy");
        let path = dir.join("config.toml");
        assert!(load_proxy().unwrap().mode == ProxyMode::Environment);
        let base = "# keep\nschema_version=1\n[repository]\nkind='github'\nlocation='example/repo'\n[extra]\nkey=1\n";
        std::fs::write(
            &path,
            format!("{base}[proxy]\nhttps='http://127.0.0.1:8080'\nother=42\n"),
        )
        .unwrap();
        let mut proxy = load_proxy().unwrap();
        assert!(proxy.mode == ProxyMode::Manual);
        proxy.no_proxy = vec![".example.org".into(), "127.0.0.0/8".into()];
        proxy.https = Some("socks5h://127.0.0.1:1080".into());
        save_proxy(&proxy).unwrap();
        assert!(load_proxy().unwrap() == proxy);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.starts_with(base));
        assert!(contents.contains("other=42"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        for invalid in [
            "not-a-url",
            "ftp://user:secret@host/",
            "http://proxy/path",
            "http://localhost:0",
            "socks5://",
        ] {
            proxy.https = Some(invalid.into());
            let error = save_proxy(&proxy).unwrap_err();
            assert!(!error.contains("secret"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        }
        proxy.https = Some("http://127.0.0.1:8080".into());
        proxy.no_proxy = vec!["10.0.0.1/33".into()];
        assert!(save_proxy(&proxy).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
    }

    #[test]
    fn frontend_extended_fields_validate_and_round_trip() {
        let (_guard, dir) = setup("frontend-ext");
        let pin = "a".repeat(64);
        save_frontend(&FrontendSection {
            active: Some("vista".into()),
            sources: vec![FrontendSource {
                id: "vista".into(),
                name: Some("Landscape Vista".into()),
                kind: RepositorySourceKind::Github,
                location: "Cloud370/landscape-vista".into(),
                tag: Some("v0.1.0-alpha.1".into()),
                prerelease: false,
                asset: Some("landscape-vista.zip".into()),
                pin_sha256: Some(pin.clone()),
            }],
        })
        .unwrap();
        let loaded = load_frontend().unwrap().unwrap();
        assert_eq!(loaded.active.as_deref(), Some("vista"));
        assert_eq!(loaded.sources[0].tag.as_deref(), Some("v0.1.0-alpha.1"));
        assert_eq!(
            loaded.sources[0].asset.as_deref(),
            Some("landscape-vista.zip")
        );
        assert_eq!(loaded.sources[0].pin_sha256.as_deref(), Some(pin.as_str()));

        let mut pages = crate::deployment::state::FrontendState {
            origin: crate::deployment::state::FrontendOrigin::Github,
            source_id: loaded.active.clone(),
            location: Some(loaded.sources[0].location.clone()),
            resolved_tag: loaded.sources[0].tag.clone(),
            asset_sha256: Some(pin.clone()),
            tree_sha256: None,
            name: None,
            version: None,
            applied_at: None,
        };
        assert!(loaded.matches_deployed(&pages));
        pages.asset_sha256 = Some("b".repeat(64));
        assert!(!loaded.matches_deployed(&pages));
        pages.asset_sha256 = Some(pin);
        pages.location = Some("other/repository".into());
        assert!(!loaded.matches_deployed(&pages));

        // tag 与 prerelease 互斥
        std::fs::write(
            dir.join("config.toml"),
            "schema_version = 1\n[repository]\nkind = \"github\"\nlocation = \"ThisSeanZhang/landscape\"\n[frontend]\nactive = \"vista\"\n[[frontend.sources]]\nid = \"vista\"\nkind = \"github\"\nlocation = \"Cloud370/landscape-vista\"\ntag = \"v0.1.0\"\nprerelease = true\n",
        )
        .unwrap();
        assert!(matches!(
            load_frontend(),
            Err(InstallError::CorruptedState(_))
        ));

        // 保留字 official 禁止作为 source id
        std::fs::write(
            dir.join("config.toml"),
            "schema_version = 1\n[repository]\nkind = \"github\"\nlocation = \"ThisSeanZhang/landscape\"\n[frontend]\n[[frontend.sources]]\nid = \"official\"\nkind = \"github\"\nlocation = \"Cloud370/landscape-vista\"\n",
        )
        .unwrap();
        assert!(matches!(
            load_frontend(),
            Err(InstallError::CorruptedState(_))
        ));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn verification_auto_probe_defaults_true_and_respects_config() {
        let (_guard, dir) = setup("verification-probe");
        assert!(resolve_auto_probe_lenient());
        for (text, expected) in [
            ("[frontend]\nactive = 7", true),
            (
                "[frontend]\nactive = 7\n[verification]\nauto_probe = false",
                false,
            ),
            (
                "[repository]\nkind = 42\n[verification]\nauto_probe = false",
                false,
            ),
            ("[bad", false),
            ("[verification]\nauto_probe = 3", false),
        ] {
            std::fs::write(dir.join("config.toml"), text).unwrap();
            assert_eq!(resolve_auto_probe_lenient(), expected);
        }
        std::fs::write(
            dir.join("config.toml"),
            "schema_version = 1\n[repository]\nkind = \"github\"\nlocation = \"ThisSeanZhang/landscape\"\n[verification]\nauto_probe = false\n",
        )
        .unwrap();
        assert!(!resolve_auto_probe_lenient());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn update_frontend_if_unchanged_detects_concurrent_changes() {
        let (_guard, dir) = setup("frontend-cas");
        let fp = frontend_section_fingerprint().unwrap();
        let change = FrontendChange::prepare(&fp, None).unwrap();
        update_frontend(|section| {
            section.sources.push(FrontendSource {
                id: "other".into(),
                name: None,
                kind: RepositorySourceKind::Github,
                location: "someone/other".into(),
                tag: None,
                prerelease: false,
                asset: None,
                pin_sha256: None,
            });
            Ok(())
        })
        .unwrap();
        assert!(change.apply().is_err());
        change.restore().unwrap();
        assert_eq!(load_frontend().unwrap().unwrap().sources[0].id, "other");
        let err = update_frontend_if_unchanged(&fp, |section| {
            section.active = Some("other".into());
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(err, InstallError::UserRefused(_)));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn corrupt_config_errors_never_leak_secret_lines() {
        let (_guard, dir) = setup("no-secret-leak");
        let secret = "super-secret-proxy-and-psk-token";
        std::fs::write(
            layout::territory_config_file(),
            format!("schema_version = 1\n[flare]\npsk = \"{secret}\n"),
        )
        .unwrap();
        let repo_err = load_repository().unwrap_err().to_string();
        let fe_err = load_frontend().unwrap_err().to_string();
        let save_err = update_flare(|_| {}).unwrap_err().to_string();
        for err in [repo_err, fe_err, save_err] {
            assert!(!err.contains(secret), "secret leaked in error: {err}");
        }
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn malformed_flare_or_ui_section_does_not_break_repository_frontend_or_sources() {
        let (_guard, dir) = setup("section-isolation");
        std::fs::write(
            layout::territory_config_file(),
            r#"schema_version = 1
ui = 42
[repository]
kind = "github"
location = "owner/landscape"
[flare]
devices = ""
forward_ports = "not-a-port"
[frontend]
active = "ui"
[[frontend.sources]]
id = "ui"
kind = "github"
location = "owner/ui"
"#,
        )
        .unwrap();
        let repo = load_repository().unwrap().unwrap();
        assert_eq!(repo.location, "owner/landscape");
        let fe = load_frontend().unwrap().unwrap();
        assert_eq!(fe.active.as_deref(), Some("ui"));
        let view = sources::read().unwrap();
        assert_eq!(view.repository.location, "owner/landscape");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}
