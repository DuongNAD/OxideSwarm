//! Protocol 13 task-list wire types and sanitization helpers (`P13-B`, design 0131 D2).

use serde::{Deserialize, Serialize};

use crate::task::{TaskId, TaskSpec, TaskStatus};

/// Maximum number of task entries returned in one `ClientResponse::TasksList` page.
pub const MAX_TASK_LIST_LIMIT: u32 = 200;

/// Maximum length in Unicode scalar values of `TaskListEntry::program` and name labels.
pub const MAX_TASK_LIST_PROGRAM_CHARS: usize = 64;

/// Filter selecting active (waiting, placed, running, trying again) or finished tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskListFilter {
    Active,
    Finished,
}

impl TaskListFilter {
    /// Canonical lowercase label for CLI and JSON output.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Finished => "finished",
        }
    }
}

/// Pagination cursor for `ClientMessage::ListTasks` (newest first by `(submitted_at_utc, task_id)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskListCursor {
    pub submitted_at_utc: u64,
    pub task_id: TaskId,
}

/// Metadata-only summary of one task returned in `ClientResponse::TasksList` (design 0131 D2).
///
/// Intentionally omits arguments, environment variables, script text, directory paths, input/output
/// file names, and task output because those fields can contain secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskListEntry {
    pub task_id: TaskId,
    pub state: TaskStatus,
    pub kind: String,
    pub program: Option<String>,
    pub worker_name: Option<String>,
    pub submitter_member_name: Option<String>,
    pub submitted_at_utc: u64,
    pub started_at_utc: Option<u64>,
    pub tries: u32,
    pub gpu: bool,
}

fn is_bidi_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' // Arabic Letter Mark
            | '\u{200E}'..='\u{200F}' // LRM, RLM
            | '\u{202A}'..='\u{202E}' // LRE, RLE, PDF, LRO, RLO
            | '\u{2066}'..='\u{2069}' // LRI, RLI, FSI, PDI
    )
}

/// Cuts off any trailing CLI arguments embedded inside a `program` string: stops at the first
/// control character, and at the first whitespace followed by `-` or `/` after the executable
/// name (so `"my tool.exe"` stays intact while `"tool --token=abc"` becomes `"tool"` and
/// `"cmd.exe /c secret"` becomes `"cmd.exe"`).
fn strip_embedded_program_args(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !is_bidi_format_char(*c))
        .take_while(|c| !c.is_control())
        .collect();
    let trimmed = cleaned.trim_start();
    let mut prev_ws = false;
    let mut cut_at = trimmed.len();
    for (idx, ch) in trimmed.char_indices() {
        if prev_ws && matches!(ch, '-' | '/') {
            cut_at = idx;
            break;
        }
        prev_ws = ch.is_whitespace();
    }
    trimmed[..cut_at].trim_end().to_string()
}

/// Extracts a safe single-line basename (`<= 64` Unicode chars) from a program path, stripping any
/// directory components (`/` or `\`), control characters, hidden bidi direction characters, and
/// embedded arguments (` -...` / ` /...`) so paths and arguments never leak over `ListTasks`.
pub fn sanitize_program_basename(raw: &str) -> Option<String> {
    let without_args = strip_embedded_program_args(raw);
    let trimmed = without_args.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    let basename = trimmed.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned = sanitize_task_list_label(basename)?;
    if cleaned == "." || cleaned == ".." {
        return None;
    }
    Some(cleaned)
}

/// Sanitizes an optional display label (`worker_name`, `submitter_member_name`, or basename) into
/// a single line of at most [`MAX_TASK_LIST_PROGRAM_CHARS`] (`64`) Unicode scalar values, removing
/// hidden Unicode bidirectional/direction characters and collapsing control characters.
pub fn sanitize_task_list_label(raw: &str) -> Option<String> {
    let collapsed = raw
        .chars()
        .filter(|c| !is_bidi_format_char(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return None;
    }
    Some(
        collapsed
            .chars()
            .take(MAX_TASK_LIST_PROGRAM_CHARS)
            .collect(),
    )
}

/// Returns `(kind, program_basename)` for a [`TaskSpec`] without ever exposing arguments,
/// environment, script text, directory paths, or file names (design 0131 D2).
pub fn task_spec_kind_and_program(spec: &TaskSpec) -> (&'static str, Option<String>) {
    match spec {
        TaskSpec::Command { program, .. } => ("command", sanitize_program_basename(program)),
        TaskSpec::ShellScript { .. } => ("shell_script", None),
        TaskSpec::RustCompilation { .. } => ("rust_compilation", None),
        TaskSpec::GpuCompute { .. } => ("gpu_compute", None),
        TaskSpec::BuiltinTest { .. } => ("builtin_test", None),
        TaskSpec::Generative3D(_) => ("generative_3d", None),
        TaskSpec::AutoRig(_) => ("auto_rig", None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;

    #[test]
    fn sanitize_program_basename_strips_paths_args_controls_bidi_and_caps_at_64_chars() {
        assert_eq!(
            sanitize_program_basename("/usr/local/bin/python3"),
            Some("python3".into())
        );
        assert_eq!(
            sanitize_program_basename(r"C:\Program Files\SecretTool\runner.exe"),
            Some("runner.exe".into())
        );
        assert_eq!(
            sanitize_program_basename(r"C:\Program Files\SecretTool\my tool.exe"),
            Some("my tool.exe".into())
        );
        assert_eq!(
            sanitize_program_basename("/opt/secret/tool\n--token=abc\r\tname"),
            Some("tool".into())
        );
        assert_eq!(
            sanitize_program_basename("tool --token=abc name"),
            Some("tool".into())
        );
        assert_eq!(
            sanitize_program_basename("/opt/bin/my tool.exe --secret=xyz /etc/shadow"),
            Some("my tool.exe".into())
        );
        assert_eq!(
            sanitize_program_basename(r"C:\Windows\System32\cmd.exe /C echo secret"),
            Some("cmd.exe".into())
        );
        assert_eq!(
            sanitize_program_basename("tool \u{202E}--token=abc"),
            Some("tool".into())
        );
        let long = format!("/secret/dir/{}", "a".repeat(90));
        let got = sanitize_program_basename(&long).unwrap();
        assert_eq!(got.chars().count(), MAX_TASK_LIST_PROGRAM_CHARS);
        assert!(!got.contains('/'));
        assert!(!got.contains("secret"));
        assert_eq!(sanitize_program_basename(""), None);
        assert_eq!(sanitize_program_basename("   "), None);
        assert_eq!(sanitize_program_basename("/"), None);
        assert_eq!(sanitize_program_basename("/a/b/.."), None);
    }

    #[test]
    fn sanitize_task_list_label_strips_unicode_bidi_direction_controls() {
        let poisoned = "alice\u{202A}\u{202B}\u{202C}\u{202D}\u{202E}\u{2066}\u{2067}\u{2068}\u{2069}\u{200E}\u{200F}\u{061C}-laptop";
        assert_eq!(
            sanitize_task_list_label(poisoned),
            Some("alice-laptop".into())
        );
        assert_eq!(sanitize_task_list_label("\u{202E}\u{2066}\u{200F}"), None);
    }

    #[test]
    fn task_spec_kind_and_program_never_exposes_script_args_or_env() {
        let cmd = TaskSpec::Command {
            program: "/home/alice/bin/ffmpeg".into(),
            args: vec!["--secret=xyz".into()],
            env: HashMap::from([("TOKEN".into(), "supersecret".into())]),
            working_dir: Some(PathBuf::from("/home/alice/proj")),
            stdin: Some(b"secret-stdin".to_vec()),
        };
        assert_eq!(
            task_spec_kind_and_program(&cmd),
            ("command", Some("ffmpeg".into()))
        );

        let sh = TaskSpec::ShellScript {
            script: "export API_KEY=secret123; echo hi".into(),
            interpreter: Some("/bin/bash".into()),
            env: HashMap::new(),
        };
        assert_eq!(task_spec_kind_and_program(&sh), ("shell_script", None));

        let rust = TaskSpec::RustCompilation {
            crate_name: "private_crate".into(),
            source_files: HashMap::from([(
                "src/lib.rs".into(),
                "const SECRET: &str = \"x\";".into(),
            )]),
            compiler_flags: vec!["--cfg=secret".into()],
            target_dir: Some(PathBuf::from("/private/target")),
        };
        assert_eq!(
            task_spec_kind_and_program(&rust),
            ("rust_compilation", None)
        );
    }

    #[test]
    fn p13_list_tasks_and_owners_round_trip_in_both_codecs_and_degrade_for_v12_peers() {
        use crate::protocol::{
            deserialize_message, deserialize_message_as_v12, serialize_message,
            serialize_message_for_peer, ClientMessage, ClientResponse, WireCodec,
        };
        use uuid::Uuid;

        let tid = TaskId(Uuid::from_u128(0x0102030405060708090a0b0c0d0e0f10));
        let cursor = TaskListCursor {
            submitted_at_utc: 1_700_000_123,
            task_id: tid,
        };
        let entry = TaskListEntry {
            task_id: tid,
            state: TaskStatus::Running,
            kind: "command".into(),
            program: Some("python3".into()),
            worker_name: Some("worker-1".into()),
            submitter_member_name: Some("phone-owner".into()),
            submitted_at_utc: 1_700_000_123,
            started_at_utc: Some(1_700_000_125),
            tries: 2,
            gpu: true,
        };

        let msgs = [
            ClientMessage::ListTasks {
                filter: TaskListFilter::Active,
                before: Some(cursor),
                limit: 50,
            },
            ClientMessage::ListOwners,
        ];
        let resps = [
            ClientResponse::TasksList {
                tasks: vec![entry],
                next: Some(cursor),
            },
            ClientResponse::OwnersList {
                member_ids: vec!["0123456789abcdef".into()],
                you_are_owner: true,
            },
        ];

        for codec in [WireCodec::Bincode, WireCodec::Json] {
            for m in &msgs {
                let bytes = serialize_message(m, codec).unwrap();
                let (decoded, seen) = deserialize_message::<ClientMessage>(&bytes).unwrap();
                assert_eq!(seen, codec);
                assert_eq!(&decoded, m);
            }
            for r in &resps {
                let bytes = serialize_message(r, codec).unwrap();
                let (decoded, seen) = deserialize_message::<ClientResponse>(&bytes).unwrap();
                assert_eq!(seen, codec);
                assert_eq!(&decoded, r);

                // Protocol 12 peer must NEVER receive TasksList or OwnersList; must degrade to Error.
                let v12_frame = serialize_message_for_peer(r, codec, 12).unwrap();
                let (v12_decoded, _) =
                    deserialize_message_as_v12::<ClientResponse>(&v12_frame).unwrap();
                assert!(
                    matches!(v12_decoded, ClientResponse::Error { ref message } if message.contains("13")),
                    "v12 peer expected protocol-13 Error over {codec:?}, got {v12_decoded:?}"
                );
            }
        }
    }
}
