//! Task placement constraints and worker tags.
//!
//! Workers describe themselves with `WorkerCapabilities::tags`; tasks ask for particular workers
//! with `Task::tags`. Both fields have always been on the wire, so nothing here changes the
//! protocol (design record `docs/design/0001-two-node-readiness.md`).
//!
//! * **Worker tags.** A worker adds [`system_tags`] (`os:<os>`, `arch:<arch>`) and `slots:<n>`
//!   itself, and its operator may add user tags ([`validate_user_tag`]). In `ListWorkers` /
//!   `ClusterStatus` answers the master adds `link:<path>`, `id:<worker uuid>`, `state:<state>`,
//!   `proto:<n>` (the protocol version the worker registered with, design 0083), `speed:<factor>`
//!   (measured relative task speed, design 0060 D4)
//!   and `feat:<feature>` (`feat:workspaces` when the worker negotiated `WORKSPACES`), and the
//!   worker adds its task isolation level as `iso:<level>` ([`IsolationLevel`], design 0033)
//!   and probed host tools as `tool:<name>` (design 0039). Together with `opt:` (task option tags
//!   such as `opt:repeatable`, design 0060 D3), those thirteen prefixes are
//!   [`RESERVED_TAG_PREFIXES`]: no user tag may start with one.
//! * **Task constraints.** `require:<key>=<value>` entries of `Task::tags`, parsed into a
//!   [`Placement`]. Keys: `os`, `arch`, `worker` (UUID or name), `iso` (a minimum
//!   [`IsolationLevel`]), `tool` (repeatable) and `tag` (repeatable). Every
//!   constraint must hold; other task tags are ignored.

use std::fmt;
use std::str::FromStr;

use uuid::Uuid;

use crate::capabilities::WorkerCapabilities;

/// Prefix of a placement constraint in `Task::tags`.
pub const REQUIRE_PREFIX: &str = "require:";
/// Prefix of the operating-system tag a worker adds itself (`os:macos`).
pub const OS_TAG_PREFIX: &str = "os:";
/// Prefix of the CPU-architecture tag a worker adds itself (`arch:aarch64`).
pub const ARCH_TAG_PREFIX: &str = "arch:";
/// Prefix of the task-concurrency limit tag a worker adds itself (`slots:4`).
pub const SLOTS_TAG_PREFIX: &str = "slots:";
/// Prefix of the connection-path tag the master adds to worker listings (`link:TCP/LAN`).
pub const LINK_TAG_PREFIX: &str = "link:";
/// Prefix of the worker-id tag the master adds to worker listings.
pub const ID_TAG_PREFIX: &str = "id:";
/// Prefix of the connection-state tag the master adds to worker listings (`state:busy`).
pub const STATE_TAG_PREFIX: &str = "state:";
/// Prefix of the task isolation tag a worker adds itself (`iso:fs+net`).
pub const ISO_TAG_PREFIX: &str = "iso:";
/// Prefix of a probed host-tool tag a worker adds itself (`tool:cargo`, `tool:rustc`, `tool:git`,
/// `tool:python`).
pub const TOOL_TAG_PREFIX: &str = "tool:";
/// Prefix of a protocol-feature tag the master adds to worker listings (`feat:workspaces`).
pub const FEAT_TAG_PREFIX: &str = "feat:";
/// Prefix of an extension tag a worker adds itself, one per extension id it understands
/// (`ext:32770`, design 0082 D4).
pub const EXT_TAG_PREFIX: &str = "ext:";
/// Prefix of the tag the master adds to a listed worker with the protocol version it registered
/// with (`proto:9`, design 0083 D4).
pub const PROTO_TAG_PREFIX: &str = "proto:";
/// Prefix of opt-in task-behavior tags set by CLI/MCP flags (`opt:repeatable`, design 0060 D3),
/// and worker/master memory-accounting tags (`opt:unified-vram`, `opt:usable-vram-mb=<MB>`, design 0067 D2).
pub const OPT_TAG_PREFIX: &str = "opt:";
/// Task tag marking a task safe to re-run speculatively if a running attempt becomes a straggler
/// (design 0060 D3).
pub const OPT_REPEATABLE_TAG: &str = "opt:repeatable";
/// Worker-advertised tag indicating unified GPU/host memory (e.g. Apple Silicon Metal) where
/// usable GPU memory is bounded by host free RAM (design 0067 D2, FEAT-9b).
pub const OPT_UNIFIED_VRAM_TAG: &str = "opt:unified-vram";
/// Prefix of the master-computed tag on `ListWorkers`/`ClusterStatus` carrying live usable GPU
/// memory in MiB (`opt:usable-vram-mb=<MB>`, design 0067 D2, FEAT-9b).
pub const OPT_USABLE_VRAM_MB_PREFIX: &str = "opt:usable-vram-mb=";
/// Prefix of the measured relative speed tag the master adds to listed workers (`speed:1.0`,
/// design 0060 D4).
pub const SPEED_TAG_PREFIX: &str = "speed:";
/// Tag the master adds to a listed worker when it negotiated `ProtocolCapabilities::WORKSPACES`.
pub const FEAT_WORKSPACES_TAG: &str = "feat:workspaces";
/// Tag the master adds to a listed worker when it opted into `--standby-master` on a v3 member
/// session and negotiated `ProtocolCapabilities::STANDBY_MASTER` (design 0131 D6, protocol 13).
pub const FEAT_STANDBY_MASTER_TAG: &str = "feat:standby-master";
/// Tag prefixes only the worker or the master (or dedicated task option flags) may set.
pub const RESERVED_TAG_PREFIXES: [&str; 13] = [
    OS_TAG_PREFIX,
    ARCH_TAG_PREFIX,
    SLOTS_TAG_PREFIX,
    LINK_TAG_PREFIX,
    ID_TAG_PREFIX,
    STATE_TAG_PREFIX,
    ISO_TAG_PREFIX,
    TOOL_TAG_PREFIX,
    FEAT_TAG_PREFIX,
    EXT_TAG_PREFIX,
    PROTO_TAG_PREFIX,
    OPT_TAG_PREFIX,
    SPEED_TAG_PREFIX,
];
/// Longest user tag, in bytes.
pub const MAX_USER_TAG_LEN: usize = 64;

/// How strongly a worker confines the processes of its tasks (design 0033).
///
/// Ordered by strength: `Off < Fs < FsNet`. A task that requires a level runs on every worker at
/// that level or above.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IsolationLevel {
    /// No OS-level confinement (the default): a task runs with the worker's own file access.
    #[default]
    Off,
    /// Files: a task writes only its own sandbox. It cannot read the owner's home, other tasks'
    /// sandboxes, the blob cache or the shared temp areas (macOS: also the per-user temp
    /// directory, `/private/tmp`, `/Users/Shared`, `/Volumes`); the system and the Rust
    /// toolchain stay readable. On macOS it also closes the non-file routes out of the sandbox
    /// (LaunchServices, preferences, Unix sockets, clipboard, terminal input, signals).
    Fs,
    /// `Fs` plus no network sockets.
    FsNet,
}

impl IsolationLevel {
    /// The spelling used by the flag, the environment variable, the config file and the tags.
    pub fn as_str(self) -> &'static str {
        match self {
            IsolationLevel::Off => "off",
            IsolationLevel::Fs => "fs",
            IsolationLevel::FsNet => "fs+net",
        }
    }

    /// The tag a worker at this level advertises (`iso:fs`).
    pub fn tag(self) -> String {
        format!("{ISO_TAG_PREFIX}{}", self.as_str())
    }

    /// Parses the level a task may ask for (`submit --require-isolation`, MCP `isolation`): `fs`
    /// or `fs+net`. `off` is refused because every worker is at least `off`, so it would
    /// constrain nothing.
    pub fn parse_required(text: &str) -> Result<Self, String> {
        match text.parse::<Self>()? {
            IsolationLevel::Off => {
                Err("a required isolation is fs or fs+net (every worker is at least off)".into())
            }
            level => Ok(level),
        }
    }

    /// The level a worker's tags advertise; no (or an unreadable) `iso:` tag counts as `Off`.
    pub fn from_tags(tags: &[String]) -> Self {
        tag_value(tags, ISO_TAG_PREFIX)
            .and_then(|v| v.parse().ok())
            .unwrap_or_default()
    }
}

impl fmt::Display for IsolationLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for IsolationLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(IsolationLevel::Off),
            "fs" => Ok(IsolationLevel::Fs),
            "fs+net" => Ok(IsolationLevel::FsNet),
            other => Err(format!(
                "unknown isolation level '{other}' (expected off, fs or fs+net)"
            )),
        }
    }
}

/// The tags every worker advertises about itself: `os:<std::env::consts::OS>` and
/// `arch:<std::env::consts::ARCH>`, for example `os:macos` and `arch:aarch64`.
pub fn system_tags() -> Vec<String> {
    vec![
        format!("{OS_TAG_PREFIX}{}", std::env::consts::OS),
        format!("{ARCH_TAG_PREFIX}{}", std::env::consts::ARCH),
    ]
}

/// Checks a tag an operator gives a worker (`worker --tag`): 1 to [`MAX_USER_TAG_LEN`] bytes,
/// no whitespace, `=` or `,`, and none of the [`RESERVED_TAG_PREFIXES`].
pub fn validate_user_tag(tag: &str) -> Result<(), String> {
    if tag.is_empty() {
        return Err("a worker tag cannot be empty".to_string());
    }
    if tag.len() > MAX_USER_TAG_LEN {
        return Err(format!(
            "worker tag `{tag}` is {} bytes long; the limit is {MAX_USER_TAG_LEN}",
            tag.len()
        ));
    }
    if tag
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '=' || c == ',')
    {
        return Err(format!(
            "worker tag `{tag}` contains whitespace, control characters, `=` or `,`"
        ));
    }
    if tag.starts_with(REQUIRE_PREFIX) {
        return Err(format!(
            "worker tag `{tag}` starts with `{REQUIRE_PREFIX}`, which is reserved for placement constraints"
        ));
    }
    if let Some(prefix) = RESERVED_TAG_PREFIXES.iter().find(|p| tag.starts_with(**p)) {
        return Err(format!(
            "worker tag `{tag}` starts with `{prefix}`, which only the worker or the master may set"
        ));
    }
    Ok(())
}

/// The value of the first tag in `tags` that starts with `prefix`, without the prefix.
pub fn tag_value<'a>(tags: &'a [String], prefix: &str) -> Option<&'a str> {
    tags.iter().find_map(|t| t.strip_prefix(prefix))
}

/// True when `tags` carries [`OPT_REPEATABLE_TAG`] (`opt:repeatable`, design 0060 D3).
pub fn is_repeatable_tags(tags: &[String]) -> bool {
    tags.iter().any(|t| t == OPT_REPEATABLE_TAG)
}

/// True when `tags` carries [`OPT_UNIFIED_VRAM_TAG`] (`opt:unified-vram`, design 0067 D2).
pub fn has_unified_vram_tag(tags: &[String]) -> bool {
    tags.iter().any(|t| t == OPT_UNIFIED_VRAM_TAG)
}

/// Parses the master-computed live usable GPU memory in MiB from [`OPT_USABLE_VRAM_MB_PREFIX`]
/// (`opt:usable-vram-mb=<MB>`), if present and valid.
pub fn listed_usable_vram_mb(tags: &[String]) -> Option<u64> {
    tag_value(tags, OPT_USABLE_VRAM_MB_PREFIX).and_then(|v| v.parse::<u64>().ok())
}

/// Validates bare (non-`require:`) tags on a submitted [`crate::task::Task`].
///
/// Rejects reserved `speed:` tags and `opt:` tags other than [`OPT_REPEATABLE_TAG`] (design 0060
/// D3/D4). `require:` constraints are validated separately by [`Placement::from_task_tags`].
pub fn validate_task_user_tags(tags: &[String]) -> Result<(), String> {
    for tag in tags {
        if tag.starts_with(REQUIRE_PREFIX) {
            continue;
        }
        if tag.starts_with(SPEED_TAG_PREFIX) {
            return Err(format!(
                "task tag `{tag}` starts with `{SPEED_TAG_PREFIX}`, which only the master may set"
            ));
        }
        if tag.starts_with(OPT_TAG_PREFIX) && tag != OPT_REPEATABLE_TAG {
            return Err(format!(
                "task tag `{tag}` starts with reserved prefix `{OPT_TAG_PREFIX}` (only `{OPT_REPEATABLE_TAG}` is supported)"
            ));
        }
    }
    Ok(())
}

/// The worker id the master put in a listed worker's tags (`id:<uuid>`), if any.
pub fn listed_worker_id(caps: &WorkerCapabilities) -> Option<Uuid> {
    tag_value(&caps.tags, ID_TAG_PREFIX).and_then(|v| v.parse().ok())
}

/// Whether the master tagged a listed worker with `feat:workspaces` (`WORKSPACES` capability).
pub fn listed_supports_workspaces(caps: &WorkerCapabilities) -> bool {
    caps.tags.iter().any(|t| t == FEAT_WORKSPACES_TAG)
}

/// The task concurrency limit (`slots:<n>`) a worker advertised in its tags, if any (`n >= 1`).
pub fn advertised_slots(caps: &WorkerCapabilities) -> Option<usize> {
    tag_value(&caps.tags, SLOTS_TAG_PREFIX)
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n >= 1)
}

/// Canonical operating-system name: lowercase, with `mac`, `darwin`, `osx`, `macosx` folded
/// into `macos` and `win`, `win32`, `win64` into `windows`. Other names are only lowercased.
pub fn normalize_os(value: &str) -> String {
    let lower = value.to_ascii_lowercase();
    match lower.as_str() {
        "mac" | "darwin" | "osx" | "macosx" => "macos".to_string(),
        "win" | "win32" | "win64" => "windows".to_string(),
        _ => lower,
    }
}

/// Canonical CPU architecture: lowercase, with `amd64`, `x64`, `x86-64` folded into `x86_64`,
/// `arm64` into `aarch64` and `i386`, `i686` into `x86`. Other names are only lowercased.
pub fn normalize_arch(value: &str) -> String {
    let lower = value.to_ascii_lowercase();
    match lower.as_str() {
        "amd64" | "x64" | "x86-64" => "x86_64".to_string(),
        "arm64" => "aarch64".to_string(),
        "i386" | "i686" => "x86".to_string(),
        _ => lower,
    }
}

/// Checks and normalizes a tool name (`require:tool=<name>`, `--require-tool`, MCP `tools`):
/// 1 to [`MAX_USER_TAG_LEN`] bytes, no whitespace, `=`, `,`, `:`, `/` or `\`, lowercased.
pub fn validate_tool_name(name: &str) -> Result<String, String> {
    if name.is_empty() {
        return Err("a tool name cannot be empty".to_string());
    }
    if name.len() > MAX_USER_TAG_LEN {
        return Err(format!(
            "tool name `{name}` is {} bytes long; the limit is {MAX_USER_TAG_LEN}",
            name.len()
        ));
    }
    if name
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '=' | ',' | ':' | '/' | '\\'))
    {
        return Err(format!(
            "tool name `{name}` contains whitespace, `=`, `,`, `:`, `/` or `\\`"
        ));
    }
    Ok(name.to_ascii_lowercase())
}

/// The placement constraints of one task. An empty `Placement` lets any worker run the task.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Placement {
    /// Canonical OS ([`normalize_os`]), matched against the worker's `os:` tag.
    pub os: Option<String>,
    /// Canonical architecture ([`normalize_arch`]), matched against the worker's `arch:` tag.
    pub arch: Option<String>,
    /// Worker UUID, or worker name (compared ignoring ASCII case).
    pub worker: Option<String>,
    /// Minimum isolation level ([`IsolationLevel`]); a worker without an `iso:` tag counts as
    /// `off`.
    pub isolation: Option<IsolationLevel>,
    /// Host tools (`tool:<name>`) the worker must all advertise, lowercase, sorted and without
    /// duplicates.
    pub tools: Vec<String>,
    /// User tags the worker must all carry, sorted and without duplicates.
    pub tags: Vec<String>,
    /// Extension ids (`ext:<id>` worker tags, design 0082 D4) the worker must all advertise,
    /// sorted and without duplicates. Not readable from `require:` task tags: the master derives
    /// them from a task's critical extensions.
    pub extensions: Vec<u16>,
}

impl Placement {
    /// True when the task has no constraint.
    pub fn is_empty(&self) -> bool {
        self.os.is_none()
            && self.arch.is_none()
            && self.worker.is_none()
            && self.isolation.is_none()
            && self.tools.is_empty()
            && self.tags.is_empty()
            && self.extensions.is_empty()
    }

    /// Adds the extension ids a worker must advertise (`ext:<id>`), keeping the list sorted.
    pub fn require_extensions(&mut self, ids: &[u16]) {
        self.extensions.extend_from_slice(ids);
        self.extensions.sort_unstable();
        self.extensions.dedup();
    }

    /// Parses the `require:` entries of a task's tags; tags without that prefix are ignored.
    ///
    /// Rejects an entry that is not `require:<key>=<value>`, an unknown key, an empty value, a
    /// second `os`, `arch`, `worker` or `iso`, an unknown isolation level, an invalid `tool`, and
    /// a `tag` that is not a valid user tag.
    pub fn from_task_tags(task_tags: &[String]) -> Result<Self, String> {
        let mut placement = Self::default();
        for tag in task_tags {
            let Some(constraint) = tag.strip_prefix(REQUIRE_PREFIX) else {
                continue;
            };
            let Some((key, value)) = constraint.split_once('=') else {
                return Err(format!(
                    "placement constraint `{tag}` is not of the form require:<key>=<value>"
                ));
            };
            if value.is_empty() {
                return Err(format!("placement constraint `{tag}` has an empty value"));
            }
            if value.chars().any(char::is_control) {
                return Err(format!(
                    "placement constraint `{tag}` contains control characters"
                ));
            }
            if key == "iso" {
                let level = value
                    .parse::<IsolationLevel>()
                    .map_err(|e| format!("placement constraint `{tag}`: {e}"))?;
                if placement.isolation.replace(level).is_some() {
                    return Err(format!(
                        "placement constraint `{key}` is given more than once"
                    ));
                }
                continue;
            }
            let slot = match key {
                "os" => &mut placement.os,
                "arch" => &mut placement.arch,
                "worker" => &mut placement.worker,
                "tool" => {
                    let tool = validate_tool_name(value)
                        .map_err(|e| format!("placement constraint `{tag}`: {e}"))?;
                    placement.tools.push(tool);
                    continue;
                }
                "tag" => {
                    validate_user_tag(value)
                        .map_err(|e| format!("placement constraint `{tag}`: {e}"))?;
                    placement.tags.push(value.to_string());
                    continue;
                }
                other => {
                    return Err(format!(
                        "unknown placement constraint `{other}` in `{tag}` (known: os, arch, worker, iso, tool, tag)"
                    ))
                }
            };
            if slot.is_some() {
                return Err(format!(
                    "placement constraint `{key}` is given more than once"
                ));
            }
            *slot = Some(match key {
                "os" => normalize_os(value),
                "arch" => normalize_arch(value),
                _ => value.to_string(),
            });
        }
        placement.tools.sort();
        placement.tools.dedup();
        placement.tags.sort();
        placement.tags.dedup();
        Ok(placement)
    }

    /// The `require:` task tags that express these constraints ([`from_task_tags`] reads them
    /// back unchanged).
    ///
    /// [`from_task_tags`]: Self::from_task_tags
    pub fn to_task_tags(&self) -> Vec<String> {
        let mut tags = Vec::new();
        if let Some(os) = &self.os {
            tags.push(format!("{REQUIRE_PREFIX}os={os}"));
        }
        if let Some(arch) = &self.arch {
            tags.push(format!("{REQUIRE_PREFIX}arch={arch}"));
        }
        if let Some(worker) = &self.worker {
            tags.push(format!("{REQUIRE_PREFIX}worker={worker}"));
        }
        if let Some(level) = self.isolation {
            tags.push(format!("{REQUIRE_PREFIX}iso={level}"));
        }
        for tool in &self.tools {
            tags.push(format!("{REQUIRE_PREFIX}tool={tool}"));
        }
        for tag in &self.tags {
            tags.push(format!("{REQUIRE_PREFIX}tag={tag}"));
        }
        tags
    }

    /// Whether a worker with this id, name and tags satisfies every constraint.
    pub fn matches(&self, worker_id: Uuid, worker_name: &str, worker_tags: &[String]) -> bool {
        let has_value = |prefix: &str, wanted: &str, normalize: fn(&str) -> String| {
            worker_tags
                .iter()
                .filter_map(|t| t.strip_prefix(prefix))
                .any(|v| normalize(v) == wanted)
        };
        if let Some(os) = &self.os {
            if !has_value(OS_TAG_PREFIX, os, normalize_os) {
                return false;
            }
        }
        if let Some(arch) = &self.arch {
            if !has_value(ARCH_TAG_PREFIX, arch, normalize_arch) {
                return false;
            }
        }
        if let Some(worker) = &self.worker {
            let by_id = worker.parse::<Uuid>().is_ok_and(|id| id == worker_id);
            if !by_id && !worker_name.eq_ignore_ascii_case(worker) {
                return false;
            }
        }
        if let Some(required) = self.isolation {
            if IsolationLevel::from_tags(worker_tags) < required {
                return false;
            }
        }
        if !self
            .tools
            .iter()
            .all(|wanted| has_value(TOOL_TAG_PREFIX, wanted, str::to_ascii_lowercase))
        {
            return false;
        }
        if !self.extensions.iter().all(|id| {
            let wanted = format!("{EXT_TAG_PREFIX}{id}");
            worker_tags.contains(&wanted)
        }) {
            return false;
        }
        self.tags.iter().all(|wanted| worker_tags.contains(wanted))
    }

    /// [`matches`](Self::matches) for a worker as `ListWorkers` reports it: its id comes from the
    /// `id:` tag the master adds (a master without it can only be matched by name).
    pub fn matches_listed(&self, caps: &WorkerCapabilities) -> bool {
        let id = listed_worker_id(caps).unwrap_or(Uuid::nil());
        self.matches(id, &caps.name, &caps.tags)
    }
}

impl fmt::Display for Placement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("any worker");
        }
        let mut parts = Vec::new();
        if let Some(os) = &self.os {
            parts.push(format!("os={os}"));
        }
        if let Some(arch) = &self.arch {
            parts.push(format!("arch={arch}"));
        }
        if let Some(worker) = &self.worker {
            parts.push(format!("worker={worker}"));
        }
        if let Some(level) = self.isolation {
            parts.push(format!("iso>={level}"));
        }
        for tool in &self.tools {
            parts.push(format!("tool={tool}"));
        }
        for tag in &self.tags {
            parts.push(format!("tag={tag}"));
        }
        for id in &self.extensions {
            parts.push(format!("ext={id}"));
        }
        f.write_str(&parts.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_system_tags_name_this_host() {
        let sys = system_tags();
        assert_eq!(sys.len(), 2);
        assert_eq!(sys[0], format!("os:{}", std::env::consts::OS));
        assert_eq!(sys[1], format!("arch:{}", std::env::consts::ARCH));
        for tag in &sys {
            // System tags are exactly what user tags may not be.
            assert!(validate_user_tag(tag).is_err(), "{tag}");
        }
    }

    #[test]
    fn test_user_tag_rules() {
        for ok in [
            "gpu-box",
            "laptop",
            "zone:home",
            "a",
            &"x".repeat(MAX_USER_TAG_LEN),
        ] {
            assert_eq!(validate_user_tag(ok), Ok(()), "{ok}");
        }
        let too_long = "x".repeat(MAX_USER_TAG_LEN + 1);
        for bad in [
            "",
            too_long.as_str(),
            "two words",
            "tab\there",
            "k=v",
            "a,b",
            "os:macos",
            "arch:x86_64",
            "slots:4",
            "link:TCP/LAN",
            "id:123",
            "state:busy",
            "iso:fs",
            "iso:off",
            "tool:cargo",
            "tool:rustc",
            "tool:git",
            "feat:workspaces",
            "ext:32770",
            "proto:10",
            "opt:repeatable",
            "speed:1.0",
        ] {
            assert!(validate_user_tag(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn test_task_user_tag_rules_and_repeatable() {
        assert!(is_repeatable_tags(&tags(&[OPT_REPEATABLE_TAG])));
        assert!(!is_repeatable_tags(&tags(&["smoke"])));
        assert_eq!(
            validate_task_user_tags(&tags(&["smoke", OPT_REPEATABLE_TAG, "require:tag=gpu"])),
            Ok(())
        );
        assert!(validate_task_user_tags(&tags(&["speed:1.0"])).is_err());
        assert!(validate_task_user_tags(&tags(&["opt:unknown"])).is_err());
        assert!(Placement::from_task_tags(&tags(&[OPT_REPEATABLE_TAG]))
            .unwrap()
            .is_empty());
        assert!(Placement::from_task_tags(&tags(&["require:tag=opt:repeatable"])).is_err());
        assert!(Placement::from_task_tags(&tags(&["require:tag=speed:1.0"])).is_err());
    }

    #[test]
    fn test_advertised_slots_parses_positive_integer_only() {
        let mut caps = WorkerCapabilities::new("w1", 8, 16384, false, false, None);
        assert_eq!(advertised_slots(&caps), None);

        caps.tags = vec!["os:linux".into(), "slots:2".into()];
        assert_eq!(advertised_slots(&caps), Some(2));

        caps.tags = vec!["slots:0".into()];
        assert_eq!(advertised_slots(&caps), None);

        caps.tags = vec!["slots:bad".into()];
        assert_eq!(advertised_slots(&caps), None);
    }

    #[test]
    fn test_parse_all_keys_and_ignore_other_tags() {
        let p = Placement::from_task_tags(&tags(&[
            "batch-7",
            "require:os=Darwin",
            "require:arch=ARM64",
            "require:worker=Mac-Air",
            "require:tool=Rustc",
            "require:tool=cargo",
            "require:tool=CARGO",
            "require:tag=laptop",
            "require:tag=fast",
            "require:tag=laptop",
        ]))
        .unwrap();
        assert_eq!(p.os.as_deref(), Some("macos"));
        assert_eq!(p.arch.as_deref(), Some("aarch64"));
        assert_eq!(p.worker.as_deref(), Some("Mac-Air"));
        assert_eq!(
            p.tools,
            tags(&["cargo", "rustc"]),
            "tools lowercased, sorted, duplicates dropped"
        );
        assert_eq!(
            p.tags,
            tags(&["fast", "laptop"]),
            "sorted, duplicates dropped"
        );
        assert!(!p.is_empty());
        assert_eq!(
            p.to_string(),
            "os=macos, arch=aarch64, worker=Mac-Air, tool=cargo, tool=rustc, tag=fast, tag=laptop"
        );
    }

    #[test]
    fn test_no_require_tags_is_empty() {
        let p = Placement::from_task_tags(&tags(&["anything", "requires:os=x"])).unwrap();
        assert!(p.is_empty());
        assert_eq!(p.to_string(), "any worker");
        assert!(p.to_task_tags().is_empty());
    }

    #[test]
    fn test_aliases() {
        for (raw, os) in [
            ("mac", "macos"),
            ("macOS", "macos"),
            ("osx", "macos"),
            ("Win", "windows"),
            ("win64", "windows"),
            ("Linux", "linux"),
            ("android", "android"),
        ] {
            assert_eq!(normalize_os(raw), os, "{raw}");
        }
        for (raw, arch) in [
            ("amd64", "x86_64"),
            ("X64", "x86_64"),
            ("x86-64", "x86_64"),
            ("arm64", "aarch64"),
            ("AArch64", "aarch64"),
            ("i686", "x86"),
            ("riscv64", "riscv64"),
        ] {
            assert_eq!(normalize_arch(raw), arch, "{raw}");
        }
    }

    #[test]
    fn test_parse_rejections() {
        for (bad, needle) in [
            ("require:os", "not of the form"),
            ("require:os=", "empty value"),
            (
                "require:gpu_vendor=nvidia",
                "unknown placement constraint `gpu_vendor`",
            ),
            ("require:=x", "unknown placement constraint ``"),
            ("require:tag=os:macos", "only the worker or the master"),
            ("require:tag=tool:cargo", "only the worker or the master"),
            ("require:tag=a b", "whitespace"),
            ("require:tool=", "empty value"),
            ("require:tool=two words", "whitespace"),
            ("require:tool=a,b", "contains whitespace"),
            ("require:tool=a:b", "contains whitespace"),
            ("require:tool=a/b", "contains whitespace"),
        ] {
            let err = Placement::from_task_tags(&tags(&[bad])).unwrap_err();
            assert!(err.contains(needle), "{bad}: {err}");
        }
        for key in ["os", "arch", "worker", "iso"] {
            let err = Placement::from_task_tags(&tags(&[
                &format!("require:{key}={}", if key == "iso" { "fs" } else { "a" }),
                &format!("require:{key}={}", if key == "iso" { "off" } else { "b" }),
            ]))
            .unwrap_err();
            assert!(err.contains("more than once"), "{key}: {err}");
        }
    }

    #[test]
    fn test_isolation_level_parses_orders_and_displays() {
        for (text, level) in [
            ("off", IsolationLevel::Off),
            ("fs", IsolationLevel::Fs),
            ("fs+net", IsolationLevel::FsNet),
            (" FS+Net ", IsolationLevel::FsNet),
        ] {
            assert_eq!(text.parse::<IsolationLevel>(), Ok(level), "{text}");
        }
        for bad in ["", "net", "fs+", "strict", "fsnet"] {
            assert!(bad.parse::<IsolationLevel>().is_err(), "{bad:?}");
        }
        for level in [
            IsolationLevel::Off,
            IsolationLevel::Fs,
            IsolationLevel::FsNet,
        ] {
            assert_eq!(level.to_string().parse(), Ok(level));
            assert_eq!(level.tag(), format!("iso:{level}"));
            assert_eq!(IsolationLevel::from_tags(&[level.tag()]), level);
        }
        assert!(IsolationLevel::Off < IsolationLevel::Fs);
        assert!(IsolationLevel::Fs < IsolationLevel::FsNet);
        assert_eq!(IsolationLevel::default(), IsolationLevel::Off);
        assert_eq!(
            IsolationLevel::from_tags(&tags(&["os:macos"])),
            IsolationLevel::Off
        );
        assert_eq!(
            IsolationLevel::from_tags(&tags(&["iso:bogus"])),
            IsolationLevel::Off
        );
    }

    #[test]
    fn test_require_isolation_matches_at_least_the_level() {
        let id = Uuid::new_v4();
        let worker = |level: Option<&str>| {
            let mut t = tags(&["os:macos"]);
            if let Some(l) = level {
                t.push(format!("iso:{l}"));
            }
            t
        };
        let need =
            |l: &str| Placement::from_task_tags(&tags(&[&format!("require:iso={l}")])).unwrap();
        let fs = need("fs");
        let fsnet = need("fs+net");
        let off = need("off");
        assert_eq!(fs.isolation, Some(IsolationLevel::Fs));
        assert_eq!(fs.to_string(), "iso>=fs");
        assert!(!fs.is_empty());
        for (w, ok_off, ok_fs, ok_fsnet) in [
            (None, true, false, false),
            (Some("off"), true, false, false),
            (Some("fs"), true, true, false),
            (Some("fs+net"), true, true, true),
        ] {
            let tags = worker(w);
            assert_eq!(off.matches(id, "w", &tags), ok_off, "off on {w:?}");
            assert_eq!(fs.matches(id, "w", &tags), ok_fs, "fs on {w:?}");
            assert_eq!(fsnet.matches(id, "w", &tags), ok_fsnet, "fs+net on {w:?}");
        }
        let err = Placement::from_task_tags(&tags(&["require:iso=strict"])).unwrap_err();
        assert!(err.contains("unknown isolation level"), "{err}");
    }

    #[test]
    fn test_task_tags_round_trip() {
        let p = Placement {
            os: Some("windows".into()),
            arch: Some("x86_64".into()),
            worker: Some("DELL-VOSTRO".into()),
            isolation: Some(IsolationLevel::FsNet),
            tools: tags(&["cargo", "git", "rustc"]),
            tags: tags(&["cpu", "office"]),
            extensions: Vec::new(),
        };
        assert_eq!(Placement::from_task_tags(&p.to_task_tags()).unwrap(), p);
    }

    #[test]
    fn test_require_tool_matches_worker_with_tool_and_avoids_worker_without() {
        let id = Uuid::new_v4();
        let need_cargo = Placement::from_task_tags(&tags(&["require:tool=cargo"])).unwrap();
        assert_eq!(need_cargo.tools, tags(&["cargo"]));
        assert_eq!(need_cargo.to_string(), "tool=cargo");
        assert!(need_cargo.matches(
            id,
            "w1",
            &tags(&["os:linux", "tool:cargo", "tool:rustc", "tool:git"])
        ));
        assert!(need_cargo.matches(id, "w1", &tags(&["tool:CARGO"])));
        assert!(
            !need_cargo.matches(id, "w2", &tags(&["os:linux", "tool:git"])),
            "require:tool=cargo must avoid a worker without tool:cargo"
        );
        assert!(
            !need_cargo.matches(id, "w3", &tags(&["os:linux", "cargo"])),
            "a bare user tag 'cargo' must not satisfy require:tool=cargo"
        );

        let need_both =
            Placement::from_task_tags(&tags(&["require:tool=cargo", "require:tool=git"])).unwrap();
        assert!(need_both.matches(id, "w1", &tags(&["tool:cargo", "tool:git"])));
        assert!(!need_both.matches(id, "w2", &tags(&["tool:cargo"])));
    }

    #[test]
    fn test_matches() {
        let id = Uuid::new_v4();
        let mac = tags(&["os:macos", "arch:aarch64", "laptop"]);
        let any = Placement::default();
        assert!(
            any.matches(id, "m", &[]),
            "no constraint matches everything"
        );

        let os = Placement::from_task_tags(&tags(&["require:os=mac"])).unwrap();
        assert!(os.matches(id, "m", &mac));
        assert!(!os.matches(id, "m", &tags(&["os:windows"])));
        assert!(
            !os.matches(id, "m", &[]),
            "a worker without an os tag never matches"
        );
        assert!(
            os.matches(id, "m", &tags(&["os:MacOS"])),
            "worker values are normalized too"
        );

        let both =
            Placement::from_task_tags(&tags(&["require:os=macos", "require:arch=x86_64"])).unwrap();
        assert!(!both.matches(id, "m", &mac), "every constraint must hold");

        let by_tag =
            Placement::from_task_tags(&tags(&["require:tag=laptop", "require:tag=gpu"])).unwrap();
        assert!(!by_tag.matches(id, "m", &mac));
        assert!(by_tag.matches(id, "m", &tags(&["laptop", "gpu"])));
    }

    #[test]
    fn test_matches_worker_by_id_or_name() {
        let id = Uuid::new_v4();
        let other = Uuid::new_v4();
        let by_id = Placement::from_task_tags(&tags(&[&format!("require:worker={id}")])).unwrap();
        assert!(by_id.matches(id, "anything", &[]));
        assert!(!by_id.matches(other, "anything", &[]));

        let by_name = Placement::from_task_tags(&tags(&["require:worker=Dell-Vostro"])).unwrap();
        assert!(
            by_name.matches(other, "DELL-VOSTRO", &[]),
            "names ignore ASCII case"
        );
        assert!(!by_name.matches(other, "dell-vostro-2", &[]));
    }

    #[test]
    fn test_matches_listed_uses_the_id_tag() {
        let id = Uuid::new_v4();
        let mut caps = WorkerCapabilities::new("MAC", 8, 16_384, true, false, None)
            .with_tags(tags(&["os:macos", "link:TCP/LAN"]));
        let pinned = Placement::from_task_tags(&tags(&[&format!("require:worker={id}")])).unwrap();
        assert_eq!(listed_worker_id(&caps), None);
        assert!(
            !pinned.matches_listed(&caps),
            "no id tag: only a name could match"
        );

        caps.tags.push(format!("id:{id}"));
        assert_eq!(listed_worker_id(&caps), Some(id));
        assert!(pinned.matches_listed(&caps));
        assert_eq!(tag_value(&caps.tags, OS_TAG_PREFIX), Some("macos"));
    }

    #[test]
    fn test_unified_and_usable_vram_tag_helpers_and_user_rejection() {
        assert!(!has_unified_vram_tag(&tags(&["os:macos"])));
        assert!(has_unified_vram_tag(&tags(&[
            "os:macos",
            OPT_UNIFIED_VRAM_TAG
        ])));

        assert_eq!(listed_usable_vram_mb(&tags(&["os:macos"])), None);
        assert_eq!(
            listed_usable_vram_mb(&tags(&["opt:usable-vram-mb=0"])),
            Some(0)
        );
        assert_eq!(
            listed_usable_vram_mb(&tags(&["opt:usable-vram-mb=12288"])),
            Some(12_288)
        );
        assert_eq!(
            listed_usable_vram_mb(&tags(&["opt:usable-vram-mb=invalid"])),
            None
        );

        assert!(validate_user_tag(OPT_UNIFIED_VRAM_TAG).is_err());
        assert!(validate_user_tag("opt:usable-vram-mb=4096").is_err());
    }

    #[test]
    fn test_parse_required_rejects_off_and_unknown_levels() {
        let err_off = IsolationLevel::parse_required("off").unwrap_err();
        assert!(
            err_off.contains("a required isolation is fs or fs+net"),
            "unexpected error for off: {err_off}"
        );
        assert!(IsolationLevel::parse_required(" OFF ").is_err());
        let err_bad = IsolationLevel::parse_required("strict").unwrap_err();
        assert!(
            err_bad.contains("unknown isolation level"),
            "unexpected error for strict: {err_bad}"
        );
        assert!(IsolationLevel::parse_required("").is_err());
        assert_eq!(IsolationLevel::parse_required("fs"), Ok(IsolationLevel::Fs));
        assert_eq!(
            IsolationLevel::parse_required(" FS+Net "),
            Ok(IsolationLevel::FsNet)
        );
    }

    #[test]
    fn test_validate_tool_name_rejects_empty_and_overlong_names() {
        let err_empty = validate_tool_name("").unwrap_err();
        assert!(
            err_empty.contains("cannot be empty"),
            "unexpected empty error: {err_empty}"
        );

        let exact = "t".repeat(MAX_USER_TAG_LEN);
        assert_eq!(validate_tool_name(&exact), Ok(exact));

        let too_long = "t".repeat(MAX_USER_TAG_LEN + 1);
        let err_len = validate_tool_name(&too_long).unwrap_err();
        assert!(
            err_len.contains(&format!("the limit is {MAX_USER_TAG_LEN}")),
            "unexpected length error: {err_len}"
        );
        let err_via_tag =
            Placement::from_task_tags(&[format!("require:tool={too_long}")]).unwrap_err();
        assert!(err_via_tag.contains(&format!("the limit is {MAX_USER_TAG_LEN}")));

        assert!(validate_tool_name("bad\\slash").is_err());
        assert!(validate_tool_name("bad\x07ctrl").is_err());
        assert_eq!(
            validate_tool_name("Cargo-Nextest"),
            Ok("cargo-nextest".to_string())
        );
    }

    #[test]
    fn test_listed_supports_workspaces_and_require_extensions() {
        let empty_caps = WorkerCapabilities::new("w-empty", 4, 8192, false, false, None);
        assert!(!listed_supports_workspaces(&empty_caps));

        let mut caps = WorkerCapabilities::new("w-ws", 4, 8192, false, false, None)
            .with_tags(tags(&["os:windows"]));
        assert!(!listed_supports_workspaces(&caps));
        caps.tags.push(FEAT_WORKSPACES_TAG.to_string());
        assert!(listed_supports_workspaces(&caps));

        let mut p = Placement::default();
        assert!(p.is_empty());
        p.require_extensions(&[40_001, 32_770, 40_001]);
        assert!(!p.is_empty());
        assert_eq!(p.extensions, vec![32_770, 40_001]);
        assert_eq!(p.to_string(), "ext=32770, ext=40001");

        // Subsequent calls merge, sort, and deduplicate without losing prior ids.
        p.require_extensions(&[32_770, 32_768]);
        assert_eq!(p.extensions, vec![32_768, 32_770, 40_001]);
        assert_eq!(p.to_string(), "ext=32768, ext=32770, ext=40001");
    }

    #[test]
    fn test_user_tag_and_placement_reject_control_chars_and_require_prefix() {
        for bad_tag in [
            "gpu\x1b[31m",
            "tag\0null",
            "bad\x07bell",
            "del\x7fchar",
            "require:gpu",
        ] {
            assert!(
                validate_user_tag(bad_tag).is_err(),
                "{bad_tag:?} must be refused by validate_user_tag"
            );
        }

        for bad_constraint in [
            "require:os=linux\x1b[31m",
            "require:arch=x86_64\0",
            "require:worker=node\x07bad",
            "require:worker=node\x1b[0m",
            "require:tag=gpu\x1b[31m",
            "require:tag=require:gpu",
        ] {
            let err = Placement::from_task_tags(&tags(&[bad_constraint])).unwrap_err();
            assert!(
                err.contains("control") || err.contains("require:"),
                "{bad_constraint:?}: unexpected error {err}"
            );
        }
    }
}
