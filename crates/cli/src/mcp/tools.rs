//! MCP tool definitions and JSON input schemas.

use serde_json::{json, Value};

use super::{ToolAnnotations, ToolDefinition};

pub(super) fn available_tools() -> Vec<ToolDefinition> {
    vec![
        status_tool(),
        workers_tool(),
        submit_tool(),
        shard_tool(),
        task_result_tool(),
        task_logs_tool(),
        cancel_tool(),
        doctor_tool(),
        workspaces_tool(),
        plan_snapshot_tool(),
        task_claim_tool(),
        task_renew_tool(),
        task_release_tool(),
        verify_tool(),
    ]
}

fn status_tool() -> ToolDefinition {
    ToolDefinition {
        name: "status",
        description:
            "Query cluster status, worker counts, or execution state of a specific task ID.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "Optional UUID of a specific task to query"
                },
                "workers": {
                    "type": "boolean",
                    "description": "Whether to include full worker summaries in cluster status"
                }
            },
            "required": []
        }),
        annotations: ToolAnnotations::read_only("Cluster or task status"),
    }
}

fn workers_tool() -> ToolDefinition {
    ToolDefinition {
            name: "workers",
            description: "List worker nodes with filtering by connected state, OS, architecture, and GPU availability.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "connected_only": {
                        "type": "boolean",
                        "description": "Show only actively connected workers (default: true)"
                    },
                    "os": {
                        "type": "string",
                        "description": "Filter by OS (e.g. linux, windows, macos)"
                    },
                    "arch": {
                        "type": "string",
                        "description": "Filter by CPU architecture (e.g. x86_64, aarch64)"
                    },
                    "gpu_only": {
                        "type": "boolean",
                        "description": "Show only workers with GPU support"
                    }
                },
                "required": []
            }),
            annotations: ToolAnnotations::read_only("List workers"),
        }
}

fn submit_tool() -> ToolDefinition {
    ToolDefinition {
            name: "submit",
            description: "Submit a compute workload (command, shell script, GPU compute, or Rust compilation) to the grid cluster with placement constraints, environment variables, staged files, and artifact retrieval.",
            input_schema: {
                let mut schema = json!({
                "type": "object",
                "properties": {
                    "type": {
                        "type": "string",
                        "enum": ["command", "shell", "gpu", "compile"],
                        "description": "Task type (default: command). Requires 'command' when 'command' (or omitted); requires 'script' or 'command' when 'shell'; requires 'source_files' or 'files' when 'compile'"
                    },
                    "command": {
                        "type": "string",
                        "description": "Command executable to run (required when type is 'command' or omitted; also accepted as shell script string when type is 'shell' and 'script' is omitted, or crate name when type is 'compile')"
                    },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Arguments for command execution (or compiler_flags when type is 'compile')"
                    },
                    "source_files": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "Source files map (relative path -> UTF-8 source text) for 'compile' tasks"
                    },
                    "script": {
                        "type": "string",
                        "description": "Explicit script content for shell tasks (when type is 'shell', either 'script' or 'command' is required)"
                    },
                    "interpreter": {
                        "type": "string",
                        "description": "Interpreter for shell task (e.g. python3, bash)"
                    },
                    "stdin": {
                        "type": "string",
                        "description": "Standard input string to feed into task"
                    },
                    "env": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "Environment variables key-value map"
                    },
                    "cores": {
                        "type": "integer",
                        "description": "Minimum CPU cores required (default: 1)"
                    },
                    "ram_mb": {
                        "type": "integer",
                        "description": "Minimum RAM in MB required (default: 0)"
                    },
                    "vram_mb": {
                        "type": "integer",
                        "description": "Minimum GPU VRAM in MB required (default: 0; > 0 implies gpu=true)"
                    },
                    "gpu": {
                        "type": "boolean",
                        "description": "Require GPU execution (default: false)"
                    },
                    "os": {
                        "type": "string",
                        "description": "Target OS placement requirement (e.g. linux, windows, macos)"
                    },
                    "arch": {
                        "type": "string",
                        "description": "Target architecture requirement (e.g. x86_64, aarch64)"
                    },
                    "worker": {
                        "type": "string",
                        "description": "Target worker name or UUID"
                    },
                    "isolation": {
                        "type": "string",
                        "enum": ["fs", "fs+net"],
                        "description": "Run only on a worker confined at least at this OS-level isolation (worker --isolation): fs or fs+net"
                    },
                    "require_tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Required worker user tags"
                    },
                    "tools": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Required worker host tools (e.g. [\"cargo\", \"rustc\", \"git\"]), matched against worker tool:<name> tags"
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "Task timeout in seconds (default: 60, or 1800 with workspace)"
                    },
                    "wait_secs": {
                        "type": "integer",
                        "description": "Whole-run client wait budget in seconds when wait is true or matrix is set (default: tasks * timeout_secs + 5; single-task wait defaults to a 30s Q55 bounded slice unless wait_secs or wait_ms is set)"
                    },
                    "wait_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 120000,
                        "description": "Bounded wait slice in milliseconds (1..=120000; implies wait=true, default 30000 when wait=true without wait_secs). Returns { task_id, status: 'running', state, timed_out: true } promptly if still running when elapsed"
                    },
                    "max_retries": {
                        "type": "integer",
                        "description": "Maximum execution retries (default: cluster default)"
                    },
                    "wait": {
                        "type": "boolean",
                        "description": "Wait synchronously for task completion and return result (default: false)"
                    },
                    "live_output": {
                        "type": "boolean",
                        "description": "Opt in to live stdout/stderr streaming on protocol 12+ workers via the non-critical 'live-output' task extension (default: true when wait is set)"
                    },
                    "matrix_dim": {
                        "type": "integer",
                        "description": "Square matrix dimension for GPU tasks (default: 64)"
                    },
                    "work_group_size": {
                        "type": "integer",
                        "description": "Workgroup tile size for GPU tasks (default: 16)"
                    },
                    "files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Local files or directories inside the working directory to stage into the sandbox via content-addressed blobs: 'LOCAL_PATH' or 'LOCAL_PATH:SANDBOX_PATH' (symbolic links and paths outside the working directory are refused)"
                    },
                    "workspace": {
                        "type": "object",
                        "description": "Run the task inside a persistent named workspace on the worker (mutually exclusive with 'files')",
                        "properties": {
                            "name": {
                                "type": "string",
                                "description": "Workspace name ([A-Za-z0-9][A-Za-z0-9._-]{0,63})"
                            },
                            "sync_dir": {
                                "type": "string",
                                "description": "Directory inside the MCP server's working directory to sync into the workspace before execution (default: '.', or null for no sync)"
                            },
                            "cwd": {
                                "type": "string",
                                "description": "Relative working directory inside the workspace for command tasks"
                            }
                        },
                        "required": ["name"]
                    },
                    "outputs": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Declared output file paths or glob patterns to retrieve upon completion"
                    }
                },
                "required": []
            });
                if let Some(props) = schema["properties"].as_object_mut() {
                    let extra = submit_extra_properties();
                    if let Value::Object(map) = extra {
                        props.extend(map);
                    }
                }
                schema["properties"]["cache"] = json!({
                    "type": "boolean",
                    "description": "Opt into the master's content-addressed action cache (default false). Requires at least one declared input ('files' or synced 'workspace.sync_dir'); cannot combine with 'verify'. Assumes task outputs depend only on spec and declared inputs — tasks reading network, clocks, randomness, or undeclared host paths may receive stale hits"
                });
                schema
            },
            annotations: ToolAnnotations {
                title: "Submit a task",
                read_only_hint: false,
                destructive_hint: true,
                idempotent_hint: false,
                open_world_hint: true,
            },
        }
}

fn submit_extra_properties() -> Value {
    json!({
                        "verify": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Implies wait. After the task completes, run it again on this many other matching workers with the same operating system and CPU architecture as the first run (see 'verify_any_system') and compare the declared outputs by BLAKE3 (reply field 'verify': status verified|mismatch, workers with their os and arch, differing files; a mismatch is an error result). Needs 'outputs' or 'verify_file'; not with 'worker'. Only for deterministic tasks"
                        },
                        "verify_file": {
                            "type": "string",
                            "description": "With 'verify': compare only this sandbox file (e.g. checksums.sha256) byte for byte instead of every declared output"
                        },
                        "verify_any_system": {
                            "type": "boolean",
                            "description": "With 'verify': let the replicas run on matching workers with another operating system or CPU architecture than the first run (default false: the same deterministic program can give different results on two systems)"
                        },
                        "repeatable": {
                            "type": "boolean",
                            "description": "Mark this task as safe to re-run speculatively on another worker if a running attempt becomes a straggler (attaches opt:repeatable)"
                        },
                        "matrix": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Implies wait. Fan out the task over the Cartesian product of placement or env:<VAR> axes (default limit 64 cells, max 256), e.g. [\"os=macos,linux\", \"tag=fast,gpu\"]. Supported keys: os, arch, worker, iso, tool, tag, and env:<VAR> for command/shell tasks. Unplaced cells are reported immediately without hanging."
                        },
                        "max_matrix_cells": {
                            "type": "integer",
                            "description": "With 'matrix': maximum expanded cells allowed (default: 64, maximum: 256)"
                        },
                        "output_dir": {
                            "type": "string",
                            "description": "Local directory inside the working directory to download declared output files into when wait is true (symbolic links and paths outside the working directory are refused)"
                        },
                        "max_output_bytes": {
                            "type": "integer",
                            "description": "Maximum escaped bytes of stdout and stderr combined to return inline (head + tail, default: 16384)"
                        }
    })
}

fn shard_tool() -> ToolDefinition {
    ToolDefinition {
            name: "shard",
            description: "Run a command, shell script, or Cargo nextest build-once test suite across N parallel shards with 1-based OX_SHARD_INDEX and OX_SHARD_TOTAL environment injection, slot-aware worker spreading, fail-fast cancellation, and optional JUnit XML merging.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "count": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 256,
                        "description": "Number of parallel shards to run (1..=256)"
                    },
                    "type": {
                        "type": "string",
                        "enum": ["command", "shell"],
                        "description": "Task execution type per shard (default: command)"
                    },
                    "command": {
                        "type": "string",
                        "description": "Executable name (or shell command string when type is 'shell')"
                    },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Command arguments (or extra cargo test / cargo nextest arguments in build_once mode)"
                    },
                    "script": {
                        "type": "string",
                        "description": "Shell script body when type is 'shell'"
                    },
                    "interpreter": {
                        "type": "string",
                        "description": "Shell interpreter override (default: sh or cmd.exe)"
                    },
                    "stdin": {
                        "type": "string",
                        "description": "Standard input string passed to command shards"
                    },
                    "env": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "Environment variables for each shard (OX_SHARD_INDEX and OX_SHARD_TOTAL are always injected)"
                    },
                    "build_once": {
                        "type": "boolean",
                        "description": "Build Rust tests once per (os, arch) and pass compiled test binaries or a nextest archive via Task::inputs"
                    },
                    "build_once_mode": {
                        "type": "string",
                        "enum": ["auto", "cargo", "nextest"],
                        "description": "Rust build_once backend: 'auto' (default: nextest if advertised, else native cargo), 'cargo', or 'nextest'"
                    },
                    "build_source": {
                        "type": "string",
                        "description": "Relative Rust project directory inside the working directory for build_once (default: '.')"
                    },
                    "fail_fast": {
                        "type": "boolean",
                        "description": "Cancel remaining in-flight shards via CancelTask on the first shard failure"
                    },
                    "junit_out": {
                        "type": "string",
                        "description": "Relative file path inside the working directory to write merged JUnit XML"
                    },
                    "junit_glob": {
                        "type": "string",
                        "description": "Sandbox-relative glob selecting per-shard JUnit XML files (default: '**/junit*.xml')"
                    },
                    "cores": { "type": "integer", "description": "Minimum CPU cores required per shard" },
                    "ram_mb": { "type": "integer", "description": "Minimum RAM in MB required per shard" },
                    "vram_mb": { "type": "integer", "description": "Minimum GPU VRAM in MB required per shard" },
                    "gpu": { "type": "boolean", "description": "Require GPU worker node" },
                    "os": { "type": "string", "description": "Required worker OS (macos, windows, linux, android)" },
                    "arch": { "type": "string", "description": "Required worker CPU arch (x86_64, aarch64)" },
                    "worker": { "type": "string", "description": "Target worker name or UUID" },
                    "isolation": { "type": "string", "description": "Minimum worker isolation level (fs, fs+net)" },
                    "require_tags": { "type": "array", "items": { "type": "string" }, "description": "Required worker user tags" },
                    "tools": { "type": "array", "items": { "type": "string" }, "description": "Required host tool tags" },
                    "timeout_secs": { "type": "integer", "description": "Per-shard execution timeout in seconds (default: 300, or 1800 with build_once)" },
                    "wait_secs": { "type": "integer", "description": "Whole-run client wait budget in seconds (default: tasks * timeout_secs + 5)" },
                    "max_retries": { "type": "integer", "description": "Maximum retries per shard" },
                    "repeatable": { "type": "boolean", "description": "Attach opt:repeatable for speculative straggler re-run" },
                    "files": { "type": "array", "items": { "type": "string" }, "description": "Local files/directories inside working directory to stage as Task::inputs" },
                    "workspace": {
                        "type": "object",
                        "description": "Single-worker persistent workspace (mutually exclusive with files and build_once)",
                        "properties": {
                            "name": { "type": "string" },
                            "sync_dir": { "type": "string" },
                            "cwd": { "type": "string" }
                        },
                        "required": ["name"]
                    },
                    "outputs": { "type": "array", "items": { "type": "string" }, "description": "Sandbox output file paths or globs to retrieve" },
                    "output_dir": { "type": "string", "description": "Local directory inside working directory to download per-shard outputs into" },
                    "max_output_bytes": { "type": "integer", "description": "Maximum escaped bytes of stdout and stderr combined across the response (default: 16384)" }
                },
                "required": ["count"]
            }),
            annotations: ToolAnnotations {
                title: "Run sharded tasks",
                read_only_hint: false,
                destructive_hint: true,
                idempotent_hint: false,
                open_world_hint: true,
            },
        }
}

fn task_result_tool() -> ToolDefinition {
    ToolDefinition {
            name: "task_result",
            description: "Fetch execution results, output logs, exit code, and artifacts for a task ID with optional blocking wait.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task_id": {
                        "type": "string",
                        "description": "Task UUID to query"
                    },
                    "wait": {
                        "type": "boolean",
                        "description": "Wait until task finishes before returning (default: false)"
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "Max polling duration when waiting in seconds (default: 30s Q55 slice unless wait_secs, timeout_secs, or wait_ms is set)"
                    },
                    "wait_secs": {
                        "type": "integer",
                        "description": "Alias for timeout_secs: client wait deadline in seconds when waiting"
                    },
                    "wait_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 120000,
                        "description": "Bounded wait slice in milliseconds (1..=120000; implies wait=true). Returns { task_id, status: 'running', state, timed_out: true } promptly if still running when elapsed"
                    },
                    "output_dir": {
                        "type": "string",
                        "description": "Local directory inside the working directory to download task output files into (symbolic links and paths outside the working directory are refused)"
                    },
                    "max_output_bytes": {
                        "type": "integer",
                        "description": "Maximum escaped bytes of stdout and stderr combined to return inline (head + tail, default: 16384)"
                    }
                },
                "required": ["task_id"]
            }),
            annotations: ToolAnnotations {
                // Only reads the task, except with `output_dir`: then it creates that directory
                // and downloads the output files into it, replacing files of the same name.
                // Downloading the same finished task again writes the same bytes.
                title: "Task result",
                read_only_hint: false,
                destructive_hint: true,
                idempotent_hint: true,
                open_world_hint: false,
            },
        }
}

fn task_logs_tool() -> ToolDefinition {
    ToolDefinition {
            name: "task_logs",
            description: "Inspect buffered live stdout/stderr output for a running or recently completed task (falling back to GetTaskResult when no live chunks are buffered).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task_id": {
                        "type": "string",
                        "description": "Task UUID whose output logs to inspect"
                    },
                    "after_seq": {
                        "type": "integer",
                        "description": "Only return live chunks with master-monotonic broker_seq strictly greater than after_seq"
                    },
                    "tail_lines": {
                        "type": "integer",
                        "description": "Maximum trailing lines to return (default: 80)"
                    },
                    "tail_bytes": {
                        "type": "integer",
                        "description": "Maximum trailing bytes to return (default: 4096)"
                    }
                },
                "required": ["task_id"]
            }),
            annotations: ToolAnnotations::read_only("Live task logs"),
        }
}

fn cancel_tool() -> ToolDefinition {
    ToolDefinition {
        name: "cancel",
        description: "Cancel a queued or running task by its UUID.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "Task UUID to cancel"
                }
            },
            "required": ["task_id"]
        }),
        annotations: ToolAnnotations {
            title: "Cancel a task",
            read_only_hint: false,
            destructive_hint: true,
            idempotent_hint: true,
            open_world_hint: false,
        },
    }
}

fn doctor_tool() -> ToolDefinition {
    ToolDefinition {
        name: "doctor",
        description:
            "Run diagnostic health checks (C1-C8) on the cluster and return a structured report.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "expect_workers": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 1024,
                    "description": "Minimum expected connected workers (0..=1024, default: 1)"
                },
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 3600,
                    "description": "Probe timeout in seconds (1..=3600, default: 60)"
                },
                "gpu_dim": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 8192,
                    "description": "Matrix dimension for GPU probe (1..=8192, default: 512)"
                },
                "spread_tasks": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 1024,
                    "description": "Number of spread check tasks (1..=1024, default: 4 per worker)"
                },
                "skip_gpu": {
                    "type": "boolean",
                    "description": "Skip GPU probe C5 (default: false)"
                },
                "skip_spread": {
                    "type": "boolean",
                    "description": "Skip workload spread check C6 (default: false)"
                },
                "skip_throughput": {
                    "type": "boolean",
                    "description": "Skip the blob throughput probe C8 (default: false)"
                }
            },
            "required": []
        }),
        annotations: ToolAnnotations {
            // Submits short probe tasks pinned to each worker; changes nothing else.
            title: "Cluster health check",
            read_only_hint: false,
            destructive_hint: false,
            idempotent_hint: true,
            open_world_hint: false,
        },
    }
}

fn workspaces_tool() -> ToolDefinition {
    ToolDefinition {
        name: "workspaces",
        description:
            "List the master's workspace affinity map (does not list workspaces stored on workers).",
        input_schema: json!({
            "type": "object",
            "properties": {},
            "required": []
        }),
        annotations: ToolAnnotations::read_only("Workspace affinity map"),
    }
}

fn plan_snapshot_tool() -> ToolDefinition {
    ToolDefinition {
            name: "plan_snapshot",
            description: "Render a compact snapshot (at most 30 lines) of the plan on the base branch (.oxideswarm/plan.toml; the working tree only when the base has none) combined with git lease refs (refs/oxideswarm/lease/<task>), contract hashes, and recent base commits.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "plan_path": {
                        "type": "string",
                        "description": "Optional path inside the server working directory to the plan TOML file (default: .oxideswarm/plan.toml)"
                    },
                    "repo_dir": {
                        "type": "string",
                        "description": "Optional repository subdirectory inside the server working directory (default: current directory)"
                    },
                    "base": {
                        "type": "string",
                        "description": "Optional base git branch or ref overriding [project].base"
                    }
                },
                "required": []
            }),
            // Fetches the lease refs into local refs; changes nothing on the remote or in the tree.
            annotations: ToolAnnotations::read_only("Team plan snapshot"),
        }
}

fn task_claim_tool() -> ToolDefinition {
    ToolDefinition {
            name: "task_claim",
            description: "Atomically claim a task lease ref (refs/oxideswarm/lease/<task_id>) via create-only git push and create an isolated worktree.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task_id": {
                        "type": "string",
                        "description": "Task id in .oxideswarm/plan.toml"
                    },
                    "holder": {
                        "type": "string",
                        "description": "Claiming agent identifier"
                    },
                    "person": {
                        "type": "string",
                        "description": "Optional human owner override"
                    },
                    "remote": {
                        "type": "string",
                        "description": "Git remote hosting refs/oxideswarm/lease/* (default: origin)"
                    },
                    "base": {
                        "type": "string",
                        "description": "Optional base branch/ref overriding [project].base"
                    },
                    "plan_path": {
                        "type": "string",
                        "description": "Optional path inside repo_dir to the plan TOML file"
                    },
                    "repo_dir": {
                        "type": "string",
                        "description": "Optional repository subdirectory inside the server working directory"
                    },
                    "branch": {
                        "type": "string",
                        "description": "Optional worktree branch name (default: team/<task_id>)"
                    },
                    "worktree_root": {
                        "type": "string",
                        "description": "Optional directory inside cwd where wt-<task_id> is created (default: <repo_dir>/.oxideswarm/worktrees)"
                    },
                    "create_worktree": {
                        "type": "boolean",
                        "description": "Create git worktree for the claimed task (default: true)"
                    },
                    "ttl_minutes": {
                        "type": "integer",
                        "description": "Lease lifetime in minutes (default: 45, range: 1..=1440)"
                    }
                },
                "required": ["task_id", "holder"]
            }),
            annotations: ToolAnnotations {
                title: "Claim a task lease",
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: false,
                open_world_hint: false,
            },
        }
}

fn task_renew_tool() -> ToolDefinition {
    ToolDefinition {
        name: "task_renew",
        description: "Renew an active task lease ref via strictly fast-forward git push.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "Task id in .oxideswarm/plan.toml"
                },
                "holder": {
                    "type": "string",
                    "description": "Current lease holder identifier"
                },
                "remote": {
                    "type": "string",
                    "description": "Git remote hosting refs/oxideswarm/lease/* (default: origin)"
                },
                "repo_dir": {
                    "type": "string",
                    "description": "Optional repository subdirectory inside the server working directory"
                },
                "expected_oid": {
                    "type": "string",
                    "description": "Optional expected remote lease commit OID"
                },
                "ttl_minutes": {
                    "type": "integer",
                    "description": "Extended lease lifetime in minutes (default: 45, range: 1..=1440)"
                },
                "blocked": {
                    "type": "boolean",
                    "description": "Optional blocked flag update"
                },
                "verify_attempts": {
                    "type": "integer",
                    "description": "Optional verify attempt counter update"
                },
                "verify_failures": {
                    "type": "integer",
                    "description": "Optional verify failure counter update"
                },
                "last_failure": {
                    "type": "string",
                    "description": "Optional short last failure summary"
                },
                "last_fingerprint": {
                    "type": "string",
                    "description": "Optional normalized failure fingerprint"
                }
            },
            "required": ["task_id", "holder"]
        }),
        annotations: ToolAnnotations {
            title: "Renew a task lease",
            read_only_hint: false,
            destructive_hint: false,
            idempotent_hint: false,
            open_world_hint: false,
        },
    }
}

fn task_release_tool() -> ToolDefinition {
    ToolDefinition {
        name: "task_release",
        description: "Delete a task lease ref (refs/oxideswarm/lease/<task_id>) on the git remote.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "Task id whose lease ref should be released"
                },
                "holder": {
                    "type": "string",
                    "description": "Expected lease holder (required unless force is true)"
                },
                "remote": {
                    "type": "string",
                    "description": "Git remote hosting refs/oxideswarm/lease/* (default: origin)"
                },
                "repo_dir": {
                    "type": "string",
                    "description": "Optional repository subdirectory inside the server working directory"
                },
                "force": {
                    "type": "boolean",
                    "description": "Force deletion even if holder is omitted or does not match (default: false)"
                }
            },
            "required": ["task_id"]
        }),
        annotations: ToolAnnotations {
            title: "Release a task lease",
            read_only_hint: false,
            destructive_hint: true,
            idempotent_hint: true,
            open_world_hint: false,
        },
    }
}

fn verify_tool() -> ToolDefinition {
    ToolDefinition {
            name: "verify",
            description: "Sync the current worktree into worker workspaces, run the task's configured verify profiles across the grid, and return compact (<= 4 KiB) failure JSON.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 64,
                        "description": "Task id declared in .oxideswarm/plan.toml"
                    },
                    "profiles": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1, "maxLength": 64 },
                        "maxItems": 32,
                        "description": "Optional subset of task verify profile names to run; the report is then marked partial"
                    },
                    "plan_path": {
                        "type": "string",
                        "description": "Optional explicit plan file inside the repository. Bypasses the read of the plan from the base branch and marks the report plan_source \"explicit\""
                    },
                    "repo_dir": {
                        "type": "string",
                        "description": "Optional repository subdirectory inside the working directory"
                    },
                    "base": {
                        "type": "string",
                        "description": "Optional git base ref overriding [project].base for owned_paths diff check"
                    },
                    "remote": {
                        "type": "string",
                        "description": "Optional git remote hosting refs/oxideswarm/lease/* (default: origin)"
                    },
                    "agent": {
                        "type": "string",
                        "description": "Optional calling agent identifier for hourly verify cap and lease holder check"
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 86400,
                        "description": "Per-task execution timeout in seconds for each verify cell (default 1800)"
                    },
                    "wait_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 86400,
                        "description": "Optional whole-run client wait budget in seconds, uploads included (default: placeable_cells * timeout_secs + 5)"
                    }
                },
                "required": ["task"]
            }),
            annotations: ToolAnnotations {
                // Replaces the synced copy in worker workspaces and runs the plan's checks; the
                // worktree's files are not changed. Every call counts against the hourly verify
                // cap (`.oxideswarm/verify/rate_limit.json`), writes `.oxideswarm/verify/<task>.json`
                // and records the attempt on `refs/oxideswarm/lease/<task>`, where repeated
                // identical failures trip the circuit breaker, so a repeated call is not idempotent.
                title: "Verify a task on the grid",
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: false,
                open_world_hint: true,
            },
        }
}
