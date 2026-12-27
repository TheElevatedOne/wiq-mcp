//! `~/.config/qemu-mcp/config.toml`. Every value but the VM itself has a default.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub default_vm: Option<String>,
    pub defaults: Defaults,
    pub vm: BTreeMap<String, VmConfig>,
    pub hooks: Hooks,
    /// The file as it was read, for a daemon that takes over a VM.
    #[serde(skip)]
    pub text: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Defaults {
    /// Folder for results, inside the project of the calling session.
    pub output_dir: String,
    /// Save a VM that nobody has used for this long. 0 turns it off.
    pub idle_save_minutes: u64,
    /// Jobs and captures keep a VM awake, but no longer than this.
    pub busy_limit_minutes: u64,
    /// RAM that has to stay free after the VM has started.
    pub min_free_ram_gb: f64,
    /// Characters in one answer. The rest goes into a file.
    pub max_text: usize,
    /// Variable that tells sessions apart.
    pub session_env: String,
    /// The helper for Windows guests, if it is not beside the program or in ../lib/qemu-mcp.
    pub guest_helper: Option<String>,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            output_dir: "captures".into(),
            idle_save_minutes: 15,
            busy_limit_minutes: 240,
            min_free_ram_gb: 3.0,
            max_text: 20_000,
            session_env: "CLAUDE_CODE_SESSION_ID".into(),
            guest_helper: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackendKind {
    #[default]
    Libvirt,
    Qmp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Os {
    #[default]
    Windows,
    Linux,
    Other,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct VmConfig {
    pub backend: BackendKind,
    pub uri: Option<String>,
    /// Name of the libvirt domain. Defaults to the name of the section.
    pub domain: Option<String>,
    /// QMP socket, for `backend = "qmp"`.
    pub socket: Option<String>,
    pub os: Os,
    pub lifecycle: Lifecycle,
    pub guest: GuestConfig,
    pub screen: Screen,
    pub usb: Usb,
    pub files: Files,
    pub confirm: Confirm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StartMode {
    #[default]
    Resume,
    Boot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StopMode {
    #[default]
    Save,
    Shutdown,
    LeaveRunning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NoSavedState {
    #[default]
    Boot,
    Refuse,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Lifecycle {
    /// `resume` uses the saved state. `boot` is for VMs that are shut down after use.
    pub start: StartMode,
    pub stop: StopMode,
    pub no_saved_state: NoSavedState,
    pub sync_clock: bool,
    /// How long a resumed and a booted guest may take until it answers.
    pub resume_timeout_s: u64,
    pub boot_timeout_s: u64,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self {
            start: StartMode::default(),
            stop: StopMode::default(),
            no_saved_state: NoSavedState::default(),
            sync_clock: true,
            resume_timeout_s: 60,
            boot_timeout_s: 300,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Channel {
    Helper,
    Agent,
    Ssh,
    None,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct GuestConfig {
    /// The best way in. The guest agent is used beside the helper when it answers.
    pub channel: Option<Channel>,
    /// Layout of the guest for typing through the virtual keyboard. Only `en-us` so far.
    pub keyboard: String,
    /// For `channel = "ssh"`.
    pub user: Option<String>,
    pub key: Option<String>,
    pub host: Option<String>,
    pub port: u16,
}

impl Default for GuestConfig {
    fn default() -> Self {
        Self { channel: None, keyboard: "en-us".into(), user: None, key: None, host: None, port: 22 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    #[default]
    Png,
    Jpeg,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Screen {
    /// Larger screens are scaled down to this many pixels on the long side.
    pub max_edge: u32,
    pub format: ImageFormat,
}

impl Default for Screen {
    fn default() -> Self {
        Self { max_edge: 1920, format: ImageFormat::Png }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Usb {
    /// `vendor:product` in hex, `*` for any product. Nothing else can be attached.
    pub allow: Vec<String>,
    /// Attach a device again when it returns with another product ID.
    pub follow_id_changes: bool,
}

impl Default for Usb {
    fn default() -> Self {
        Self { allow: Vec::new(), follow_id_changes: true }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Files {
    /// Folders of the host that `file_push` may read.
    pub read: Vec<String>,
    /// Folders of the host that `file_pull` and captures may write.
    pub write: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Guarded {
    CheckpointRestore,
    PowerOff,
    DiscardSavedState,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Confirm {
    /// Actions that need the user's answer.
    pub actions: Vec<Guarded>,
}

impl Default for Confirm {
    fn default() -> Self {
        Self { actions: vec![Guarded::CheckpointRestore, Guarded::PowerOff, Guarded::DiscardSavedState] }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Hooks {
    /// Shell commands. When this one fails, the VM is not started and its output is the answer.
    pub before_start: Option<String>,
    /// Runs as soon as the VM runs, before its guest is ready. From here on its RAM is really
    /// in use, so a reservation that `before_start` made can be replaced by a small one.
    pub after_start: Option<String>,
    /// Runs every `renew_minutes` while the VM is in use, and when a session takes over a VM
    /// that already runs.
    pub renew: Option<String>,
    pub renew_minutes: u64,
    /// Runs after the VM was saved, and after a start that failed.
    pub after_save: Option<String>,
    /// Variables of the calling session that hooks get to see.
    pub pass_env: Vec<String>,
}

impl Default for Hooks {
    fn default() -> Self {
        Self {
            before_start: None,
            after_start: None,
            renew: None,
            renew_minutes: 60,
            after_save: None,
            pass_env: vec!["CLAUDE_CODE_SESSION_ID".into()],
        }
    }
}

impl Config {
    pub fn path() -> PathBuf {
        match std::env::var_os("QEMU_MCP_CONFIG") {
            Some(path) => PathBuf::from(path),
            None => dirs::config_dir().unwrap_or_default().join("qemu-mcp/config.toml"),
        }
    }

    pub fn load() -> Result<Self> {
        let path = Self::path();
        let text = std::fs::read_to_string(&path).with_context(|| {
            format!("no config at {}. Copy the example: qemu-mcp config example > {0}", path.display())
        })?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    pub fn changed_at() -> Option<SystemTime> {
        std::fs::metadata(Self::path()).ok()?.modified().ok()
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut config: Config = toml::from_str(text)?;
        config.text = text.to_owned();
        if let Some(name) = &config.default_vm
            && !config.vm.contains_key(name)
        {
            bail!("default_vm = \"{name}\", but there is no [vm.{name}]");
        }
        config.defaults.check().context("[defaults]")?;
        let mut machines: BTreeMap<String, &str> = BTreeMap::new();
        for (name, vm) in &config.vm {
            vm.check(name).with_context(|| format!("[vm.{name}]"))?;
            // Two owners of one VM would know nothing of each other.
            if let Some(other) = machines.insert(vm.machine(name), name) {
                bail!("[vm.{other}] and [vm.{name}] are the same virtual machine");
            }
        }
        Ok(config)
    }

    /// The VM with this name, the default one, or the only one.
    pub fn pick(&self, name: Option<&str>) -> Result<(String, VmConfig)> {
        let name = match name.or(self.default_vm.as_deref()) {
            Some(name) => name,
            None if self.vm.len() == 1 => self.vm.keys().next().unwrap(),
            None => bail!("name one of the VMs in the config: {}", self.names()),
        };
        match self.vm.get(name) {
            Some(vm) => Ok((name.to_owned(), vm.clone())),
            None => bail!("no VM called \"{name}\" in the config. There are: {}", self.names()),
        }
    }

    fn names(&self) -> String {
        if self.vm.is_empty() { "none".into() } else { self.vm.keys().cloned().collect::<Vec<_>>().join(", ") }
    }
}

impl Defaults {
    fn check(&self) -> Result<()> {
        if !(0.0..=1e6).contains(&self.min_free_ram_gb) {
            bail!("min_free_ram_gb = {} is not an amount of RAM", self.min_free_ram_gb);
        }
        if self.max_text < 1000 {
            bail!("max_text = {} is too small for an answer. The least is 1000", self.max_text);
        }
        Ok(())
    }
}

impl VmConfig {
    /// What the backend works on, for a section with this name.
    pub fn machine(&self, name: &str) -> String {
        match self.backend {
            BackendKind::Libvirt => format!("{} {}", self.uri(), self.domain.as_deref().unwrap_or(name)),
            BackendKind::Qmp => self.socket.clone().unwrap_or_default(),
        }
    }

    pub fn uri(&self) -> &str {
        self.uri.as_deref().unwrap_or("qemu:///system")
    }

    fn check(&self, name: &str) -> Result<()> {
        // Files are named after the VM.
        if name.is_empty() || name.starts_with('.') || name.contains(|c: char| c == '/' || c.is_control()) {
            bail!("a VM cannot have this name. Use `domain` for the name that libvirt knows");
        }
        if self.backend == BackendKind::Qmp && self.socket.is_none() {
            bail!("backend = \"qmp\" needs `socket`");
        }
        if self.channel() == Channel::Ssh && (self.guest.user.is_none() || self.guest.key.is_none()) {
            bail!("channel = \"ssh\" needs `user` and `key`");
        }
        if self.channel() == Channel::Helper && self.os != Os::Windows {
            bail!("the helper only exists for Windows guests. Use \"agent\", \"ssh\" or \"none\"");
        }
        if self.guest.keyboard != "en-us" {
            bail!("keyboard = \"{}\" is not supported, only \"en-us\"", self.guest.keyboard);
        }
        for pattern in &self.usb.allow {
            UsbPattern::parse(pattern)?;
        }
        Ok(())
    }

    pub fn channel(&self) -> Channel {
        self.guest.channel.unwrap_or(match (self.backend, self.os) {
            (BackendKind::Qmp, _) | (_, Os::Other) => Channel::None,
            (_, Os::Windows) => Channel::Helper,
            (_, Os::Linux) => Channel::Agent,
        })
    }

    pub fn start_timeout(&self, resumed: bool) -> Duration {
        Duration::from_secs(if resumed { self.lifecycle.resume_timeout_s } else { self.lifecycle.boot_timeout_s })
    }
}

/// `045e:*` or `045e:028e`
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct UsbPattern {
    pub vendor: u16,
    pub product: Option<u16>,
}

impl UsbPattern {
    pub fn parse(text: &str) -> Result<Self> {
        let parse = || {
            let (vendor, product) = text.split_once(':')?;
            let hex = |s: &str| u16::from_str_radix(s.trim(), 16).ok();
            let product = if product.trim() == "*" { None } else { Some(hex(product)?) };
            Some(Self { vendor: hex(vendor)?, product })
        };
        parse().with_context(|| format!("\"{text}\" is not a USB ID like 045e:028e or 045e:*"))
    }

    pub fn matches(&self, vendor: u16, product: u16) -> bool {
        self.vendor == vendor && self.product.is_none_or(|p| p == product)
    }
}

/// Replaces a leading `~`.
pub fn expand(path: &str) -> PathBuf {
    match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            dirs::home_dir().unwrap_or_default().join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(path),
    }
}

/// `path` with links and `..` resolved as far as it exists, so that it can be compared
/// with the allowed folders.
pub fn resolve(path: &Path) -> Result<PathBuf> {
    let mut missing = Vec::new();
    let mut at = std::path::absolute(path)?;
    loop {
        match at.canonicalize() {
            Ok(mut real) => {
                real.extend(missing.iter().rev());
                return Ok(real);
            }
            Err(_) => {
                let Some(name) = at.file_name() else { bail!("{} has no usable parent folder", path.display()) };
                missing.push(name.to_owned());
                at.pop();
            }
        }
    }
}

/// Fails unless `path` lies in one of `folders`.
pub fn check_inside(path: &Path, folders: &[String], what: &str) -> Result<PathBuf> {
    let real = resolve(path)?;
    let allowed = folders.iter().filter_map(|f| expand(f).canonicalize().ok()).any(|f| real.starts_with(f));
    if !allowed {
        bail!(
            "{} is outside the folders this VM may {what}: {}. The user can extend `files.{what}` in the config",
            path.display(),
            if folders.is_empty() { "none".into() } else { folders.join(", ") }
        );
    }
    Ok(real)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vm_needs_only_its_section() {
        let config = Config::parse("[vm.win11]").unwrap();
        let (name, vm) = config.pick(None).unwrap();
        assert_eq!(name, "win11");
        assert_eq!(vm.channel(), Channel::Helper);
        assert_eq!(vm.lifecycle.stop, StopMode::Save);
        assert_eq!(vm.confirm.actions.len(), 3);
    }

    #[test]
    fn mistakes_are_named() {
        let error = |text| format!("{:#}", Config::parse(text).unwrap_err());
        assert!(error("[defaults]\nmin_free_ram_gb = -1").contains("min_free_ram_gb = -1"));
        assert!(error("[defaults]\nmin_free_ram_gb = nan").contains("min_free_ram_gb"));
        assert!(error("[defaults]\nmax_text = 0").contains("max_text = 0"));
        assert!(error("[vm.\"../a\"]").contains("this name"));
        assert!(error("[vm.a]\n[vm.b]\ndomain = \"a\"").contains("[vm.a] and [vm.b] are the same"));
        assert!(Config::parse("[vm.a]\n[vm.b]\ndomain = \"a\"\nuri = \"qemu:///session\"").is_ok());
        // With the place.
        assert!(error("[vm.a]\n\n[vm.a.lifecycle]\nstop = \"sleep\"").contains("line 4"));
        assert!(error("default_vm = \"a\"").contains("[vm.a]"));
        assert!(error("[vm.a]\nbackend = \"qmp\"").contains("socket"));
        assert!(error("[vm.a]\nosx = 1").contains("osx"));
        assert!(error("[vm.a.usb]\nallow = [\"xyz\"]").contains("xyz"));
    }

    #[test]
    fn the_example_is_valid() {
        Config::parse(include_str!("../../../data/config.example.toml")).unwrap();
    }

    #[test]
    fn usb_patterns() {
        let any = UsbPattern::parse("045e:*").unwrap();
        assert!(any.matches(0x045e, 0x02ff) && !any.matches(0x046d, 0x02ff));
        assert!(!UsbPattern::parse("045e:028e").unwrap().matches(0x045e, 0x02ff));
    }

    #[test]
    fn paths_cannot_climb_out() {
        let dir = std::env::temp_dir().join(format!("qemu-mcp-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("in")).unwrap();
        let allowed = vec![dir.join("in").display().to_string()];
        assert!(check_inside(&dir.join("in/new/file"), &allowed, "write").is_ok());
        assert!(check_inside(&dir.join("in/../out"), &allowed, "write").is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
