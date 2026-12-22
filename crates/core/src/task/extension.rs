//! The task extension slot (design 0082): `Extension`, the registry of ids, the limits and the
//! receiver rules, re-exported from [`crate::task`].

use super::{Task, TaskId};
use serde::{Deserialize, Serialize};

/// Most extensions in one list (`Task::extensions` or `TaskRequirements::extensions`).
pub const MAX_EXTENSIONS_PER_LIST: usize = 16;
/// Most bytes in the value of one extension.
pub const MAX_EXTENSION_BYTES: usize = 64 * 1024;
/// Most extension value bytes in one task, both lists together.
pub const MAX_TASK_EXTENSION_BYTES: usize = 256 * 1024;
/// First id of the experimental range (`0x8000..=0xFFFF`): no release build assigns one.
pub const EXPERIMENTAL_EXTENSION_ID_MIN: u16 = 0x8000;

/// One optional field of a task that an older build need not understand (design 0082 D1).
///
/// A receiver that does not know `id` ignores a non-critical extension (and keeps it when it
/// relays the task) and refuses a task with a critical one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extension {
    /// Registry id ([`EXTENSION_REGISTRY`]); `0` is invalid.
    pub id: u16,
    /// `true`: a receiver that does not know `id` must refuse the task.
    pub critical: bool,
    /// The value; its layout belongs to the registry entry of `id`.
    #[serde(with = "extension_bytes")]
    pub bytes: Vec<u8>,
}

/// Serde helper for [`Extension::bytes`]: lowercase hex in JSON, the plain `Vec<u8>` layout
/// (length, then the bytes) in bincode.
pub mod extension_bytes {
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.serialize_str(&crate::cluster_auth::hex_encode(bytes))
        } else {
            serializer.serialize_bytes(bytes)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        struct HexVisitor;
        impl serde::de::Visitor<'_> for HexVisitor {
            type Value = Vec<u8>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a hexadecimal string")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                crate::cluster_auth::hex_decode(v)
                    .ok_or_else(|| E::custom("extension bytes are not valid hexadecimal"))
            }
        }
        struct BytesVisitor;
        impl<'de> serde::de::Visitor<'de> for BytesVisitor {
            type Value = Vec<u8>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a byte array")
            }

            fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                Ok(v.to_vec())
            }

            fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
                Ok(v)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(4096));
                while let Some(b) = seq.next_element::<u8>()? {
                    out.push(b);
                }
                Ok(out)
            }
        }
        if deserializer.is_human_readable() {
            deserializer.deserialize_str(HexVisitor)
        } else {
            deserializer.deserialize_byte_buf(BytesVisitor)
        }
    }
}

/// Which extension list an id belongs to (design 0082 D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionList {
    /// [`Task::extensions`]: what the worker does with the task.
    Task,
    /// [`TaskRequirements::extensions`]: what the scheduler matches on.
    Requirements,
}

impl ExtensionList {
    pub fn as_str(self) -> &'static str {
        match self {
            ExtensionList::Task => "Task",
            ExtensionList::Requirements => "Requirements",
        }
    }
}

/// Who reads an extension (design 0082 D3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionScope {
    /// Only the master's scheduler or admission reads it; the master strips it from the copy of
    /// the task it sends to a worker.
    Master,
    /// Only the worker reads it: a worker must advertise `ext:<id>` to receive the task.
    Worker,
    /// Both read it.
    Both,
}

impl ExtensionScope {
    /// True when a worker must understand the extension.
    pub fn needs_worker(self) -> bool {
        matches!(self, ExtensionScope::Worker | ExtensionScope::Both)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ExtensionScope::Master => "Master",
            ExtensionScope::Worker => "Worker",
            ExtensionScope::Both => "Both",
        }
    }
}

/// One entry of the extension registry (design 0082 D3).
#[derive(Debug, Clone, Copy)]
pub struct ExtensionInfo {
    /// `0` is invalid; `1..=0x7FFF` are assigned by a design record, in order;
    /// `0x8000..=0xFFFF` are experimental and used by tests.
    pub id: u16,
    /// Short lowercase name for logs and error messages.
    pub name: &'static str,
    /// The list the id belongs to.
    pub list: ExtensionList,
    /// The value `critical` must carry (anything that restricts where or how a task runs is
    /// critical; a hint is not).
    pub critical: bool,
    /// Who reads the extension.
    pub scope: ExtensionScope,
    /// Checks that `bytes` hold a valid value of this extension.
    pub decode: fn(&[u8]) -> Result<(), String>,
}

/// Extension id for opt-in content-addressed action caching (design 0100).
pub const ACTION_CACHE_EXTENSION_ID: u16 = 1;
/// Payload byte enabling read-write action cache lookup and population (design 0100).
pub const ACTION_CACHE_EXT_PAYLOAD_READ_WRITE: u8 = 0x01;

fn decode_action_cache(bytes: &[u8]) -> Result<(), String> {
    if bytes == [ACTION_CACHE_EXT_PAYLOAD_READ_WRITE] {
        Ok(())
    } else {
        Err(format!(
            "action-cache extension requires a 1-byte mode flag [0x{ACTION_CACHE_EXT_PAYLOAD_READ_WRITE:02x}], got {} byte(s)",
            bytes.len()
        ))
    }
}

/// Registry id of the non-critical worker-scoped `"live-output"` task extension (AX-3, design 0109).
///
/// Id `1` is allocated to `CACHE-1` (`action-cache`, design 0100) and id `2` is reserved for
/// `TOOL-2` (`tool-packs`, design 0110) on the protocol 12 train (design 0123).
pub const LIVE_OUTPUT_EXTENSION_ID: u16 = 3;
/// Payload byte enabling opt-in live stdout/stderr streaming (AX-3, design 0109 D1).
pub const LIVE_OUTPUT_EXT_ENABLED: u8 = 0x01;

fn decode_live_output(bytes: &[u8]) -> Result<(), String> {
    if bytes == [LIVE_OUTPUT_EXT_ENABLED] {
        Ok(())
    } else {
        Err(format!(
            "live-output extension expects exactly [0x{LIVE_OUTPUT_EXT_ENABLED:02x}], got {} byte(s)",
            bytes.len()
        ))
    }
}

/// The extensions this build knows; the wire layout test records this table.
pub const EXTENSION_REGISTRY: &[ExtensionInfo] = &[
    ExtensionInfo {
        id: ACTION_CACHE_EXTENSION_ID,
        name: "action-cache",
        list: ExtensionList::Task,
        critical: false,
        scope: ExtensionScope::Master,
        decode: decode_action_cache,
    },
    ExtensionInfo {
        id: LIVE_OUTPUT_EXTENSION_ID,
        name: "live-output",
        list: ExtensionList::Task,
        critical: false,
        scope: ExtensionScope::Worker,
        decode: decode_live_output,
    },
];

/// Test-only registry (experimental id range), visible to this crate's tests and, through the
/// `test-extensions` feature, to the dev-dependencies of the master and worker crates.
#[cfg(any(test, feature = "test-extensions"))]
pub const TEST_EXTENSION_REGISTRY: &[ExtensionInfo] = &[
    ExtensionInfo {
        id: 0x8001,
        name: "test-hint",
        list: ExtensionList::Task,
        critical: false,
        scope: ExtensionScope::Worker,
        decode: test_decode,
    },
    ExtensionInfo {
        id: 0x8002,
        name: "test-worker-limit",
        list: ExtensionList::Task,
        critical: true,
        scope: ExtensionScope::Worker,
        decode: test_decode,
    },
    ExtensionInfo {
        id: 0x8003,
        name: "test-master-limit",
        list: ExtensionList::Task,
        critical: true,
        scope: ExtensionScope::Master,
        decode: test_decode,
    },
    ExtensionInfo {
        id: 0x8004,
        name: "test-requirement",
        list: ExtensionList::Requirements,
        critical: true,
        scope: ExtensionScope::Both,
        decode: test_decode,
    },
];

/// Test decoder: any value but a single `0xFF` byte is valid.
#[cfg(any(test, feature = "test-extensions"))]
fn test_decode(bytes: &[u8]) -> Result<(), String> {
    if bytes == [0xFF] {
        Err("the value 0xFF is invalid".to_string())
    } else {
        Ok(())
    }
}

/// The registry entry of `id`, if this build knows it.
pub fn extension_info(id: u16) -> Option<&'static ExtensionInfo> {
    let found = EXTENSION_REGISTRY.iter().find(|e| e.id == id);
    #[cfg(any(test, feature = "test-extensions"))]
    let found = found.or_else(|| TEST_EXTENSION_REGISTRY.iter().find(|e| e.id == id));
    found
}

/// The worker tags (`ext:<id>`, decimal) for every extension a worker of this build understands:
/// those whose scope needs a worker (design 0082 D4).
pub fn worker_extension_tags() -> Vec<String> {
    let all = EXTENSION_REGISTRY.iter();
    #[cfg(any(test, feature = "test-extensions"))]
    let all = all.chain(TEST_EXTENSION_REGISTRY.iter());
    let mut ids: Vec<u16> = all
        .filter(|e| e.scope.needs_worker())
        .map(|e| e.id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids.into_iter()
        .map(|id| format!("{}{id}", crate::placement::EXT_TAG_PREFIX))
        .collect()
}

/// Checks the two lists of task `task_id` as `enforcer` (`"master"` or `"worker"`, for messages).
///
/// Order (design 0082 D2): bounds and ids first, so a malformed list never reaches the
/// per-extension rules; then, per extension, known ids against the registry (list, `critical`,
/// value) and unknown critical ids refused. An unknown non-critical id is accepted untouched.
fn check_extension_lists(
    task_id: TaskId,
    task_list: &[Extension],
    requirement_list: &[Extension],
    enforcer: &str,
) -> Result<(), String> {
    let lists = [
        (ExtensionList::Task, task_list),
        (ExtensionList::Requirements, requirement_list),
    ];
    let mut total: usize = 0;
    for (list, items) in lists {
        if items.len() > MAX_EXTENSIONS_PER_LIST {
            return Err(format!(
                "Task {task_id}: {} extensions in the {} list; the limit is {MAX_EXTENSIONS_PER_LIST}",
                items.len(),
                list.as_str()
            ));
        }
        let mut seen: Vec<u16> = Vec::with_capacity(items.len());
        for ext in items {
            if ext.id == 0 {
                return Err(format!("Task {task_id}: extension id 0 is invalid"));
            }
            if ext.bytes.len() > MAX_EXTENSION_BYTES {
                return Err(format!(
                    "Task {task_id}: extension {} is {} bytes long; the limit is {MAX_EXTENSION_BYTES}",
                    ext.id,
                    ext.bytes.len()
                ));
            }
            if seen.contains(&ext.id) {
                return Err(format!(
                    "Task {task_id}: extension {} appears more than once in the {} list",
                    ext.id,
                    list.as_str()
                ));
            }
            seen.push(ext.id);
            total += ext.bytes.len();
        }
    }
    if total > MAX_TASK_EXTENSION_BYTES {
        return Err(format!(
            "Task {task_id}: the extensions hold {total} bytes; the limit is {MAX_TASK_EXTENSION_BYTES}"
        ));
    }
    for (list, items) in lists {
        for ext in items {
            match extension_info(ext.id) {
                Some(info) => {
                    if info.list != list {
                        return Err(format!(
                            "Task {task_id}: extension {} ({}) belongs in the {} list, not the {} list",
                            ext.id,
                            info.name,
                            info.list.as_str(),
                            list.as_str()
                        ));
                    }
                    if info.critical != ext.critical {
                        return Err(format!(
                            "Task {task_id}: extension {} ({}) must have critical = {}",
                            ext.id, info.name, info.critical
                        ));
                    }
                    (info.decode)(&ext.bytes).map_err(|e| {
                        format!(
                            "Task {task_id}: extension {} ({}) is invalid: {e}",
                            ext.id, info.name
                        )
                    })?;
                }
                None if ext.critical => {
                    return Err(format!(
                        "Task {task_id} needs extension {}, which this {enforcer} does not support",
                        ext.id
                    ));
                }
                None => {}
            }
        }
    }
    Ok(())
}

impl Task {
    /// Attaches the non-critical `"live-output"` extension so a protocol 12 worker streams live
    /// stdout/stderr chunks during execution (AX-3, design 0109 D1).
    pub fn with_live_output(mut self) -> Self {
        if !self.has_live_output() {
            self.extensions.push(Extension {
                id: LIVE_OUTPUT_EXTENSION_ID,
                critical: false,
                bytes: vec![LIVE_OUTPUT_EXT_ENABLED],
            });
        }
        self
    }

    /// True when the task carries the valid `"live-output"` extension (`[0x01]`).
    pub fn has_live_output(&self) -> bool {
        self.extensions.iter().any(|e| {
            e.id == LIVE_OUTPUT_EXTENSION_ID
                && !e.critical
                && e.bytes.as_slice() == [LIVE_OUTPUT_EXT_ENABLED]
        })
    }

    /// Every extension of the task, `Task` list first.
    pub fn all_extensions(&self) -> impl Iterator<Item = &Extension> {
        self.extensions
            .iter()
            .chain(self.requirements.extensions.iter())
    }

    /// Checks the extension lists as `enforcer` (`"master"` at submit, `"worker"` at assignment;
    /// design 0082 D2).
    pub fn validate_extensions(&self, enforcer: &str) -> Result<(), String> {
        check_extension_lists(
            self.id,
            &self.extensions,
            &self.requirements.extensions,
            enforcer,
        )
    }

    /// The ids of the known critical extensions that a worker must understand (scope `Worker` or
    /// `Both`), sorted and without duplicates. The scheduler places the task only on workers that
    /// advertise `ext:<id>` for each (design 0082 D4).
    pub fn required_extension_ids(&self) -> Vec<u16> {
        let mut ids: Vec<u16> = self
            .all_extensions()
            .filter(|e| e.critical)
            .filter(|e| extension_info(e.id).is_some_and(|i| i.scope.needs_worker()))
            .map(|e| e.id)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// The constraints the scheduler places this task by: the `require:` tags
    /// ([`Task::placement`]) plus an `ext:<id>` requirement for each id of
    /// [`Task::required_extension_ids`] (design 0082 D4).
    pub fn scheduling_placement(&self) -> Result<crate::placement::Placement, String> {
        let mut placement = self.placement()?;
        placement.require_extensions(&self.required_extension_ids());
        Ok(placement)
    }

    /// Removes the extensions whose scope is `Master` (the worker cannot enforce them and would
    /// refuse a critical one as unknown); the master keeps the stored task whole.
    pub fn strip_master_extensions(&mut self) {
        let keep = |e: &Extension| {
            !extension_info(e.id).is_some_and(|i| i.scope == ExtensionScope::Master)
        };
        self.extensions.retain(keep);
        self.requirements.extensions.retain(keep);
    }

    /// True when this task must never be sent to a peer speaking protocol `version`: it carries a
    /// critical `Worker`/`Both` extension (the receiver must enforce it) and the peer is below the
    /// extension protocol, so `for_peer` would strip the restriction (design 0083, defense in
    /// depth: placement already keeps such a task off a v9 worker).
    pub fn withheld_from_peer(&self, version: u32) -> bool {
        version < EXTENSION_PROTOCOL_VERSION && !self.required_extension_ids().is_empty()
    }

    /// The copy of this task a peer speaking protocol `version` may receive (design 0083 D3).
    ///
    /// `Master`-scope extensions are removed. For `version` below 10 (the layout before the
    /// extension slot) both extension lists are cleared: a v9 worker never advertises `ext:<id>`,
    /// so a task with a critical `Worker`/`Both` extension is never placed on it, and what is left
    /// is non-critical, which is defined as ignorable. The stored task keeps every extension; only
    /// this copy for the wire changes.
    pub fn for_peer(&self, version: u32) -> Task {
        let mut copy = self.clone();
        copy.strip_master_extensions();
        if version < EXTENSION_PROTOCOL_VERSION {
            copy.extensions.clear();
            copy.requirements.extensions.clear();
        }
        copy
    }

    /// Opts this task into the master's content-addressed action cache (`CACHE-1`, design 0100).
    pub fn with_action_cache(mut self) -> Self {
        self.extensions
            .retain(|ext| ext.id != ACTION_CACHE_EXTENSION_ID);
        self.extensions.push(Extension {
            id: ACTION_CACHE_EXTENSION_ID,
            critical: false,
            bytes: vec![ACTION_CACHE_EXT_PAYLOAD_READ_WRITE],
        });
        self
    }

    /// True when this task opts into read-write action caching.
    pub fn is_action_cache_enabled(&self) -> bool {
        self.extensions.iter().any(|ext| {
            ext.id == ACTION_CACHE_EXTENSION_ID
                && ext.bytes == [ACTION_CACHE_EXT_PAYLOAD_READ_WRITE]
        })
    }

    /// Removes the action-cache opt-in extension (e.g. for `--verify` spot-check replicas).
    pub fn strip_action_cache(&mut self) {
        self.extensions
            .retain(|ext| ext.id != ACTION_CACHE_EXTENSION_ID);
    }

    /// True when the task declares explicit content-addressed inputs, inline staged files, or a
    /// pinned workspace tree source suitable for deterministic cache keying.
    pub fn has_declared_cache_inputs(&self) -> bool {
        !self.inputs.is_empty()
            || !self.staged_files.is_empty()
            || self
                .workspace
                .as_ref()
                .is_some_and(|ws| ws.source.is_some())
    }
}

/// The first protocol version whose `Task` and `TaskRequirements` carry `extensions`.
pub const EXTENSION_PROTOCOL_VERSION: u32 = 10;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::{TaskRequirements, TaskSpec};
    use serde::de::value::{Error as ValueError, SeqDeserializer};
    use serde::de::{Deserializer, Visitor};

    enum StubBinaryInput<'a> {
        Bytes(&'a [u8]),
        Seq(&'a [u8]),
        WrongType,
    }

    /// Minimal non-human-readable deserializer that routes `deserialize_byte_buf` to the exact
    /// `BytesVisitor` method under test (`visit_bytes`, `visit_seq`, or an invalid type triggering
    /// `expecting`).
    struct NonHumanBytesDeserializer<'a>(StubBinaryInput<'a>);

    impl<'de> Deserializer<'de> for NonHumanBytesDeserializer<'de> {
        type Error = ValueError;

        fn is_human_readable(&self) -> bool {
            false
        }

        fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            match self.0 {
                StubBinaryInput::Bytes(b) => visitor.visit_bytes(b),
                StubBinaryInput::Seq(b) => {
                    visitor.visit_seq(SeqDeserializer::new(b.iter().copied()))
                }
                StubBinaryInput::WrongType => visitor.visit_u64(42),
            }
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map struct enum identifier ignored_any
        }
    }

    #[test]
    fn test_extension_bytes_visitors_and_expecting_messages() {
        let json_err =
            serde_json::from_str::<Extension>(r#"{"id":1,"critical":false,"bytes":123}"#)
                .unwrap_err()
                .to_string();
        assert!(
            json_err.contains("a hexadecimal string"),
            "HexVisitor::expecting must describe hex string, got: {json_err}"
        );

        let via_bytes =
            extension_bytes::deserialize(NonHumanBytesDeserializer(StubBinaryInput::Bytes(&[
                0xde, 0xad,
            ])))
            .unwrap();
        assert_eq!(via_bytes, vec![0xde, 0xad]);

        let via_seq =
            extension_bytes::deserialize(NonHumanBytesDeserializer(StubBinaryInput::Seq(&[
                0xca, 0xfe,
            ])))
            .unwrap();
        assert_eq!(via_seq, vec![0xca, 0xfe]);

        let bin_err =
            extension_bytes::deserialize(NonHumanBytesDeserializer(StubBinaryInput::WrongType))
                .unwrap_err()
                .to_string();
        assert!(
            bin_err.contains("a byte array"),
            "BytesVisitor::expecting must describe byte array, got: {bin_err}"
        );
    }

    #[test]
    fn test_extension_scope_as_str() {
        assert_eq!(ExtensionScope::Master.as_str(), "Master");
        assert_eq!(ExtensionScope::Worker.as_str(), "Worker");
        assert_eq!(ExtensionScope::Both.as_str(), "Both");
    }

    #[test]
    fn test_task_withheld_from_peer_and_for_peer_protocol_boundaries() {
        let mut plain = Task::new(
            TaskSpec::new_command("echo", vec!["hi".to_string()]),
            TaskRequirements::generic(1, 60),
        );
        plain.extensions.push(Extension {
            id: 0x8001, // non-critical Worker hint
            critical: false,
            bytes: vec![1],
        });
        plain.extensions.push(Extension {
            id: 0x8003, // critical Master-only
            critical: true,
            bytes: vec![2],
        });

        assert!(!plain.withheld_from_peer(EXTENSION_PROTOCOL_VERSION - 1));
        assert!(!plain.withheld_from_peer(EXTENSION_PROTOCOL_VERSION));
        assert!(!plain.withheld_from_peer(EXTENSION_PROTOCOL_VERSION + 1));

        let mut critical = plain.clone();
        critical.extensions.push(Extension {
            id: 0x8002, // critical Worker
            critical: true,
            bytes: vec![3],
        });
        critical.requirements.extensions.push(Extension {
            id: 0x8004, // critical Both (Requirements)
            critical: true,
            bytes: vec![4],
        });

        assert!(critical.withheld_from_peer(EXTENSION_PROTOCOL_VERSION - 1));
        assert!(!critical.withheld_from_peer(EXTENSION_PROTOCOL_VERSION));
        assert!(!critical.withheld_from_peer(EXTENSION_PROTOCOL_VERSION + 1));

        // for_peer strips Master-scope extensions at every version, and clears both lists only
        // strictly below EXTENSION_PROTOCOL_VERSION.
        let v9 = critical.for_peer(EXTENSION_PROTOCOL_VERSION - 1);
        assert!(v9.extensions.is_empty());
        assert!(v9.requirements.extensions.is_empty());

        for version in [EXTENSION_PROTOCOL_VERSION, EXTENSION_PROTOCOL_VERSION + 1] {
            let copy = critical.for_peer(version);
            let task_ids: Vec<u16> = copy.extensions.iter().map(|e| e.id).collect();
            let req_ids: Vec<u16> = copy.requirements.extensions.iter().map(|e| e.id).collect();
            assert_eq!(
                task_ids,
                vec![0x8001, 0x8002],
                "version {version} must strip Master-only 0x8003 and retain non-Master extensions"
            );
            assert_eq!(
                req_ids,
                vec![0x8004],
                "version {version} must retain Requirements extensions"
            );
        }
    }

    #[test]
    fn ma3_extension_parser_and_validator_error_paths() {
        // 1. JSON hex decoding refuses odd length, invalid ASCII, and non-ASCII UTF-8.
        for bad_json in [
            r#"{"id":1,"critical":false,"bytes":"abc"}"#,
            r#"{"id":1,"critical":false,"bytes":"zz"}"#,
            r#"{"id":1,"critical":false,"bytes":"éé"}"#,
        ] {
            let err = serde_json::from_str::<Extension>(bad_json)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("not valid hexadecimal"),
                "expected invalid hex error for {bad_json}, got: {err}"
            );
        }

        let base_task = || {
            Task::new(
                TaskSpec::new_command("echo", vec!["ok".to_string()]),
                TaskRequirements::generic(1, 30),
            )
        };

        // 2. More than MAX_EXTENSIONS_PER_LIST in Task or Requirements list is rejected.
        let mut too_many_task = base_task();
        for i in 1..=(MAX_EXTENSIONS_PER_LIST as u16 + 1) {
            too_many_task.extensions.push(Extension {
                id: 0x9000 + i,
                critical: false,
                bytes: vec![],
            });
        }
        assert!(too_many_task
            .validate_extensions("master")
            .unwrap_err()
            .contains("Task list"));

        let mut too_many_req = base_task();
        for i in 1..=(MAX_EXTENSIONS_PER_LIST as u16 + 1) {
            too_many_req.requirements.extensions.push(Extension {
                id: 0x9100 + i,
                critical: false,
                bytes: vec![],
            });
        }
        assert!(too_many_req
            .validate_extensions("master")
            .unwrap_err()
            .contains("Requirements list"));

        // 3. Extension id 0, single extension > MAX_EXTENSION_BYTES, and duplicate id in list.
        let mut id_zero = base_task();
        id_zero.extensions.push(Extension {
            id: 0,
            critical: false,
            bytes: vec![],
        });
        assert!(id_zero
            .validate_extensions("master")
            .unwrap_err()
            .contains("extension id 0 is invalid"));

        let mut oversized_one = base_task();
        oversized_one.extensions.push(Extension {
            id: 0x9200,
            critical: false,
            bytes: vec![0u8; MAX_EXTENSION_BYTES + 1],
        });
        assert!(oversized_one
            .validate_extensions("master")
            .unwrap_err()
            .contains(&format!("limit is {MAX_EXTENSION_BYTES}")));

        let mut duplicate = base_task();
        duplicate.extensions.push(Extension {
            id: 0x9201,
            critical: false,
            bytes: vec![1],
        });
        duplicate.extensions.push(Extension {
            id: 0x9201,
            critical: false,
            bytes: vec![2],
        });
        assert!(duplicate
            .validate_extensions("master")
            .unwrap_err()
            .contains("appears more than once"));

        // 4. Combined total across Task + Requirements exceeding MAX_TASK_EXTENSION_BYTES
        //    (each single entry is <= MAX_EXTENSION_BYTES).
        let mut over_total = base_task();
        for i in 0..3u16 {
            over_total.extensions.push(Extension {
                id: 0x9300 + i,
                critical: false,
                bytes: vec![0u8; MAX_EXTENSION_BYTES],
            });
        }
        for i in 0..2u16 {
            over_total.requirements.extensions.push(Extension {
                id: 0x9400 + i,
                critical: false,
                bytes: vec![0u8; MAX_EXTENSION_BYTES],
            });
        }
        assert!(over_total
            .validate_extensions("master")
            .unwrap_err()
            .contains(&format!("limit is {MAX_TASK_EXTENSION_BYTES}")));

        // 5. Known registry entry in wrong list, wrong critical flag, and failing decode ([0xFF]).
        let mut wrong_list = base_task();
        wrong_list.extensions.push(Extension {
            id: 0x8004, // Requirements-only
            critical: true,
            bytes: vec![],
        });
        assert!(wrong_list
            .validate_extensions("master")
            .unwrap_err()
            .contains("belongs in the Requirements list"));

        let mut wrong_critical = base_task();
        wrong_critical.extensions.push(Extension {
            id: 0x8001, // non-critical hint
            critical: true,
            bytes: vec![],
        });
        assert!(wrong_critical
            .validate_extensions("master")
            .unwrap_err()
            .contains("must have critical = false"));

        let mut bad_decode = base_task();
        bad_decode.extensions.push(Extension {
            id: 0x8001,
            critical: false,
            bytes: vec![0xFF],
        });
        assert!(bad_decode
            .validate_extensions("master")
            .unwrap_err()
            .contains("0xFF is invalid"));

        // 6. Unknown critical id is rejected naming the enforcer; unknown non-critical passes.
        let mut unknown_crit = base_task();
        unknown_crit.extensions.push(Extension {
            id: 0x7777,
            critical: true,
            bytes: vec![],
        });
        let crit_err = unknown_crit.validate_extensions("worker").unwrap_err();
        assert!(
            crit_err.contains("worker does not support"),
            "expected enforcer name in error, got: {crit_err}"
        );

        let mut unknown_noncrit = base_task();
        unknown_noncrit.extensions.push(Extension {
            id: 0x7778,
            critical: false,
            bytes: vec![1, 2, 3],
        });
        assert!(unknown_noncrit.validate_extensions("worker").is_ok());
    }
}
