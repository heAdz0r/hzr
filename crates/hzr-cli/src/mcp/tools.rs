use std::collections::BTreeSet;
use std::sync::LazyLock;

use serde_json::{Value, json};

pub(super) const MCP_EXEC_TIMEOUT_MAX_MS: u64 = 1_800_000;
pub(super) const MCP_PATH_MAX_BYTES: usize = 4096;
pub(super) const MCP_PATCH_BLOCK_MAX_BYTES: usize = 65_536;
pub(super) const MCP_CREATE_CONTENT_MAX_BYTES: usize = 192 * 1024;

#[derive(Clone, Debug)]
pub(super) struct ToolDefinition {
    pub kind: ToolKind,
    wire: Value,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum ToolKind {
    MemoryRecall,
    MemoryGet,
    MemoryStore,
    MemoryForget,
    MemoryUpdate,
    MemoryPrune,
    Search,
    ContextPlan,
    Codec,
    Read,
    Write,
    Exec,
    Observability,
    Doctor,
}

impl ToolKind {
    const fn name(self) -> &'static str {
        match self {
            Self::MemoryRecall => "hzr_memory_recall",
            Self::MemoryGet => "hzr_memory_get",
            Self::MemoryStore => "hzr_memory_store",
            Self::MemoryForget => "hzr_memory_forget",
            Self::MemoryUpdate => "hzr_memory_update",
            Self::MemoryPrune => "hzr_memory_prune",
            Self::Search => "hzr_search",
            Self::ContextPlan => "hzr_context_plan",
            Self::Codec => "hzr_codec",
            Self::Read => "hzr_read",
            Self::Write => "hzr_write",
            Self::Exec => "hzr_exec",
            Self::Observability => "hzr_observability",
            Self::Doctor => "hzr_doctor",
        }
    }
}

impl ToolDefinition {
    fn new(kind: ToolKind, mut wire: Value) -> Self {
        wire.as_object_mut()
            .expect("internal MCP definition must be an object")
            .insert("name".into(), Value::String(kind.name().into()));
        Self { kind, wire }
    }

    fn name(&self) -> &'static str {
        self.kind.name()
    }
}

pub(super) fn tool_contract(name: &str) -> Option<&'static ToolDefinition> {
    tool_definition_registry()
        .iter()
        .find(|definition| definition.name() == name)
}

fn strict_object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": properties,
        "required": required,
    })
}

fn nullable_string() -> Value {
    json!({"type": ["string", "null"]})
}

fn memory_source_schema() -> Value {
    json!({
        "anyOf": [
            strict_object(
                json!({
                    "type": {"const": "claude_code"},
                    "session_id": {"type": "string"},
                    "file_path": nullable_string()
                }),
                &["type", "session_id", "file_path"]
            ),
            strict_object(
                json!({
                    "type": {"const": "conversation"},
                    "thread_id": {"type": "string"}
                }),
                &["type", "thread_id"]
            ),
            strict_object(json!({"type": {"const": "manual"}}), &["type"])
        ]
    })
}

fn memory_record_schema() -> Value {
    strict_object(
        json!({
            "score": {"type": ["number", "null"]},
            "id": {"type": "string"},
            "created_at": {"type": "string"},
            "updated_at": {"type": "string"},
            "last_accessed": {"type": "string"},
            "access_count": {"type": "integer", "minimum": 0},
            "weight": {"type": "number"},
            "topic": {"type": "string"},
            "summary": {"type": "string"},
            "raw_excerpt": nullable_string(),
            "keywords": {"type": "array", "items": {"type": "string"}},
            "importance": {"type": "string", "enum": ["critical", "high", "medium", "low"]},
            "source": memory_source_schema(),
            "related_ids": {"type": "array", "items": {"type": "string"}},
            "scope": {"type": "string", "enum": ["user", "project", "org"]}
        }),
        &[
            "score",
            "id",
            "created_at",
            "updated_at",
            "last_accessed",
            "access_count",
            "weight",
            "topic",
            "summary",
            "raw_excerpt",
            "keywords",
            "importance",
            "source",
            "related_ids",
            "scope",
        ],
    )
}

fn search_hit_schema() -> Value {
    strict_object(
        json!({
            "path": {"type": "string"},
            "score": {"type": "number"},
            "matched_lines": {"type": "integer", "minimum": 0},
            "snippets": {
                "type": "array",
                "items": strict_object(
                    json!({
                        "lines": {
                            "type": "array",
                            "items": strict_object(
                                json!({
                                    "line": {"type": "integer", "minimum": 0},
                                    "text": {"type": "string"}
                                }),
                                &["line", "text"]
                            )
                        },
                        "matched_terms": {"type": "array", "items": {"type": "string"}}
                    }),
                    &["lines"]
                )
            }
        }),
        &["path", "score", "matched_lines", "snippets"],
    )
}

fn token_count_schema() -> Value {
    strict_object(
        json!({
            "value": {"type": "integer", "minimum": 0},
            "source": {"type": "string", "enum": ["provider", "model_tokenizer", "estimate"]}
        }),
        &["value", "source"],
    )
}

fn context_candidate_schema() -> Value {
    strict_object(
        json!({
            "id": {"type": "string"},
            "source": {"type": "string", "enum": ["exact", "index", "context", "memory"]},
            "content_ref": {"type": "string"},
            "path": nullable_string(),
            "symbol": nullable_string(),
            "symbol_unavailable_reason": {
                "type": "string",
                "enum": ["whole_file_candidate", "outline_unavailable", "no_enclosing_symbol", "not_applicable"]
            },
            "line_start": {"type": ["integer", "null"], "minimum": 0},
            "line_end": {"type": ["integer", "null"], "minimum": 0},
            "source_rank": {"type": "integer", "minimum": 0},
            "relevance": {"type": "number"},
            "tokens": token_count_schema(),
            "freshness": {"type": "string"},
            "trust": {"type": "string"},
            "provenance": strict_object(
                json!({
                    "source": {"type": "string"},
                    "content_hash": {"type": "string"},
                    "generation": nullable_string(),
                    "canonical_ref": nullable_string(),
                    "derived_by": nullable_string()
                }),
                &["source", "content_hash", "generation", "canonical_ref", "derived_by"]
            )
        }),
        &[
            "id",
            "source",
            "content_ref",
            "path",
            "symbol",
            "line_start",
            "line_end",
            "source_rank",
            "relevance",
            "tokens",
            "freshness",
            "trust",
            "provenance",
        ],
    )
}

fn context_pack_schema() -> Value {
    strict_object(
        json!({
            "selected": {"type": "array", "items": context_candidate_schema()},
            "rejected": {
                "type": "array",
                "items": strict_object(
                    json!({"candidate_id": {"type": "string"}, "reason": {"type": "string"}}),
                    &["candidate_id", "reason"]
                )
            },
            "used": token_count_schema(),
            "hard_limit": {"type": "integer", "minimum": 0},
            "coverage": {"type": "number"},
            "confidence": {"type": "number", "description": "Ranking diagnostic, not a probability; see ranking."},
            "ranking": strict_object(
                json!({"method": {"type": "string"}, "calibrated": {"type": "boolean"}}),
                &["method", "calibrated"]
            ),
            "budget_exceeded": {"type": "boolean"}
        }),
        &[
            "selected",
            "rejected",
            "used",
            "hard_limit",
            "coverage",
            "confidence",
            "ranking",
            "budget_exceeded",
        ],
    )
}

fn fork_result_properties(content_key: &str, content_schema: Value) -> Value {
    json!({
        (content_key): content_schema,
        "stderr": {"type": "string"},
        "termination": {"type": "string", "enum": ["exited", "signaled", "timed_out", "cancelled"]},
        "exit_code": {"type": ["integer", "null"]},
        "signal": {"type": ["integer", "null"]},
        "duration_ms": {"type": "integer", "minimum": 0},
        "stdout_sha256": {"type": "string"},
        "stderr_sha256": {"type": "string"},
        "stdout_truncated": {"type": "boolean"},
        "stderr_truncated": {"type": "boolean"}
    })
}

fn fork_result_schema(content_key: &str, content_schema: Value) -> Value {
    strict_object(
        fork_result_properties(content_key, content_schema),
        &[
            content_key,
            "stderr",
            "termination",
            "exit_code",
            "signal",
            "duration_ms",
            "stdout_sha256",
            "stderr_sha256",
            "stdout_truncated",
            "stderr_truncated",
        ],
    )
}

fn engine_health_schema() -> Value {
    strict_object(
        json!({
            "name": {"type": "string"},
            "version": nullable_string(),
            "state": {"type": "string", "enum": ["ready", "degraded", "rebuilding", "stopped"]},
            "detail": nullable_string()
        }),
        &["name", "version", "state", "detail"],
    )
}

fn health_schema() -> Value {
    strict_object(
        json!({
            "protocol_version": {"type": "integer", "minimum": 1},
            "hzr_version": {"type": "string"},
            "state": {"type": "string", "enum": ["ready", "degraded", "rebuilding", "stopped"]},
            "workspace_root": nullable_string(),
            "engines": {"type": "array", "items": engine_health_schema()},
            "capabilities": {"type": "array", "items": {"type": "string"}}
        }),
        &[
            "protocol_version",
            "hzr_version",
            "state",
            "workspace_root",
            "engines",
            "capabilities",
        ],
    )
}

fn doctor_schema() -> Value {
    strict_object(
        json!({
            "hzr_version": {"type": "string"},
            "config_path": {"type": "string"},
            "data_dir": {"type": "string"},
            "workspace": {"type": "string"},
            "healthy": {"type": "boolean"},
            "checks": {
                "type": "array",
                "items": strict_object(
                    json!({
                        "name": {"type": "string"},
                        "status": {"type": "string", "enum": ["pass", "warning", "error"]},
                        "detail": {"type": "string"}
                    }),
                    &["name", "status", "detail"]
                )
            },
            "client_workspace_bindings": {
                "type": "array",
                "items": {"type": "object"}
            },
            "response_codec_coverage": {
                "type": "array",
                "items": {"type": "object"}
            },
            // 0.8.1: readiness has been part of the report since 0.8.0; the strict output
            // contract rejected every live hzr_doctor call until it was declared here.
            "readiness": {"type": "object"},
            "repair": {"type": ["object", "null"]},
            "fidelity_reconcile": {"type": ["object", "null"]},
            "fleet_reconcile": {"type": ["object", "null"]},
            "orphan_cleanup": {"type": ["array", "null"], "items": {"type": "object"}},
            // 0.11.2: `--fix` report fields DoctorReport already serializes.
            "accounting_gap_repair": {"type": ["integer", "null"], "minimum": 0},
            "client_ownership_repair": {"type": ["array", "null"], "items": {"type": "object"}}
        }),
        &[
            "hzr_version",
            "config_path",
            "data_dir",
            "workspace",
            "healthy",
            "readiness",
            "checks",
            "client_workspace_bindings",
            "response_codec_coverage",
        ],
    )
}

fn read_result_schema() -> Value {
    strict_object(
        json!({
            "files": {"type": "array", "items": strict_object(json!({
                "path": {"type": "string"}, "source_sha256": {"type": "string"},
                "source_bytes": {"type": "integer"}, "total_lines": {"type": "integer"},
                "from": {"type": "integer"}, "to": {"type": "integer"},
                "next_line": {"type": ["integer", "null"]}, "complete": {"type": "boolean"},
                "content": {"type": "string"},
                "cost_advice": strict_object(json!({
                    "method": {"type": "string"}, "requests": {"type": "integer"},
                    "produced_tokens_estimated": {"type": "integer"},
                    "repeated_source_tokens_estimated": {"type": "integer"},
                    "full_result_tokens_estimated": {"type": "integer"},
                    "next_action": {"type": "string"}, "next_missing_from": {"type": ["integer", "null"]},
                    "next_missing_to": {"type": ["integer", "null"]}
                }), &["method", "requests", "produced_tokens_estimated", "repeated_source_tokens_estimated", "full_result_tokens_estimated", "next_action", "next_missing_from", "next_missing_to"])
            }), &["path", "source_sha256", "source_bytes", "total_lines", "from", "to", "next_line", "complete", "content"])},
            "remaining_paths": {"type": "array", "items": {"type": "string"}},
            "estimated_tokens": {"type": "integer"}, "max_tokens": {"type": "integer"}
        }),
        &["files", "remaining_paths", "estimated_tokens", "max_tokens"],
    )
}

fn raw_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition::new(
            ToolKind::MemoryGet,
            json!({
                "title": "Get HZR Memory",
                "description": "Retrieve one exact memory ID in the selected namespace without repeating semantic recall.",
                "inputSchema": strict_object(json!({
                    "id": {"type": "string", "minLength": 1, "maxLength": 128},
                    "scope": {"type": "string", "enum": ["project", "global"], "default": "project"}
                }), &["id"]),
                "outputSchema": strict_object(json!({
                    "id": {"type": "string"}, "topic": {"type": "string"},
                    "updated_at": {"type": "string"}, "summary": {"type": "string"},
                    "raw_excerpt": {"type": ["string", "null"]}
                }), &["id", "topic", "updated_at", "summary", "raw_excerpt"]),
                "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": false}
            }),
        ),
        ToolDefinition::new(
            ToolKind::MemoryRecall,
            json!({
                "title": "Recall HZR Memory",
                "description": "Recall durable decisions, resolved errors and preferences before \
            re-reading prior work. Defaults to this repository plus explicitly user-global memory; \
            memories from another repository are never returned.",
                "inputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "query": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Natural-language description of the decision, fact or prior context to recall.",
                        },
                        "topic": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": 64,
                            "pattern": "^[a-z0-9]+(?:-[a-z0-9]+)*$",
                            "description": "Optional exact memory kind such as architecture, preference or resolved-error.",
                        },
                        "keyword": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Optional keyword filter applied by the memory engine.",
                        },
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 50,
                            "default": 5,
                            "description": "Maximum memories returned.",
                        },
                        "max_tokens": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 16000,
                            "default": 4000,
                            "description": "Token budget; excess IDs go to omitted_ids.",
                        },
                        "scope": {
                            "type": "string",
                            "enum": ["project", "global", "project_and_global"],
                            "default": "project_and_global",
                            "description": "project_and_global returns this repository plus explicit user-wide memory. Use project or global to restrict the lookup.",
                        },
                        "full": {
                            "type": "boolean",
                            "default": false,
                            "description": "Return full bodies (default trims at 700 chars; use hzr_memory_get for more).",
                        },
                    },
                    "required": ["query"],
                },
                "outputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "count": {"type": "integer", "minimum": 0},
                        "total_matches": {"type": "integer", "minimum": 0},
                        "memories": {"type": "array", "items": memory_record_schema()},
                        "truncated": {"type": "boolean"},
                        "omitted_ids": {"type": "array", "items": {"type": "string"}},
                        "estimated_tokens": {"type": "integer", "minimum": 0},
                    },
                    "required": ["count", "total_matches", "memories"],
                },
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "openWorldHint": false,
                },
            }),
        ),
        ToolDefinition::new(
            ToolKind::MemoryStore,
            json!({
                "title": "Store HZR Memory",
                "description": "Persist one durable decision, preference, resolved error or completed \
            handoff in the single HZR-owned store. Do not store ephemeral progress, raw tool output, \
            credentials or speculative conclusions.",
                "inputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "topic": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": 64,
                            "pattern": "^[a-z0-9]+(?:-[a-z0-9]+)*$",
                            "description": "Stable memory kind such as architecture, preference or resolved-error.",
                        },
                        "content": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Self-contained durable fact including the decision and why it matters.",
                        },
                        "importance": {
                            "type": "string",
                            "enum": ["critical", "high", "medium", "low"],
                            "default": "medium",
                            "description": "Retrieval priority. Reserve critical for invariants whose omission can cause harm.",
                        },
                        "keywords": {
                            "type": "array",
                            "maxItems": 32,
                            "items": {"type": "string", "minLength": 1},
                            "description": "Optional exact retrieval terms; at most 32.",
                        },
                        "scope": {
                            "type": "string",
                            "enum": ["project", "global"],
                            "default": "project",
                            "description": "Use global only for a user-wide preference or rule; project is the safe default for repository facts.",
                        },
                    },
                    "required": ["topic", "content"],
                },
                "outputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "transport": {"type": "string", "enum": ["http", "stdio_mcp", "cli"]},
                        "memory": {"anyOf": [memory_record_schema(), {"type": "null"}]},
                    },
                    "required": ["transport", "memory"],
                },
                "annotations": {
                    "readOnlyHint": false,
                    "destructiveHint": false,
                    "idempotentHint": false,
                    "openWorldHint": false,
                },
            }),
        ),
        ToolDefinition::new(
            ToolKind::MemoryForget,
            json!({
                "title": "Forget HZR Memory",
                "description": "Delete one memory only after HZR verifies that it belongs to the selected project or global namespace.",
                "inputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "id": {"type": "string", "minLength": 1, "maxLength": 128},
                        "scope": {
                            "type": "string",
                            "enum": ["project", "global"],
                            "default": "project"
                        }
                    },
                    "required": ["id"]
                },
                "outputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "affected_ids": {"type": "array", "items": {"type": "string"}},
                        "dry_run": {"type": "boolean"}
                    },
                    "required": ["affected_ids", "dry_run"]
                },
                "annotations": {
                    "readOnlyHint": false,
                    "destructiveHint": true,
                    "idempotentHint": false,
                    "openWorldHint": false
                }
            }),
        ),
        ToolDefinition::new(
            ToolKind::MemoryUpdate,
            json!({
                "title": "Update HZR Memory",
                "description": "Replace one memory in place only after HZR verifies namespace ownership.",
                "inputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "id": {"type": "string", "minLength": 1, "maxLength": 128},
                        "content": {"type": "string", "minLength": 1},
                        "importance": {"type": "string", "enum": ["critical", "high", "medium", "low"]},
                        "keywords": {"type": "array", "maxItems": 32, "items": {"type": "string", "minLength": 1}},
                        "scope": {
                            "type": "string",
                            "enum": ["project", "global"],
                            "default": "project"
                        }
                    },
                    "required": ["id", "content"]
                },
                "outputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "affected_ids": {"type": "array", "items": {"type": "string"}},
                        "dry_run": {"type": "boolean"}
                    },
                    "required": ["affected_ids", "dry_run"]
                },
                "annotations": {
                    "readOnlyHint": false,
                    "destructiveHint": true,
                    "idempotentHint": true,
                    "openWorldHint": false
                }
            }),
        ),
        ToolDefinition::new(
            ToolKind::MemoryPrune,
            json!({
                "title": "Prune HZR Memory",
                "description": "Preview or delete low-weight memories only inside the selected HZR namespace. Dry-run defaults to true.",
                "inputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "threshold": {"type": "number", "minimum": 0, "maximum": 1, "default": 0.1},
                        "dry_run": {"type": "boolean", "default": true},
                        "scope": {
                            "type": "string",
                            "enum": ["project", "global"],
                            "default": "project"
                        }
                    },
                    "required": []
                },
                "outputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "affected_ids": {"type": "array", "items": {"type": "string"}},
                        "dry_run": {"type": "boolean"}
                    },
                    "required": ["affected_ids", "dry_run"]
                },
                "annotations": {
                    "readOnlyHint": false,
                    "destructiveHint": true,
                    "idempotentHint": false,
                    "openWorldHint": false
                }
            }),
        ),
        ToolDefinition::new(
            ToolKind::Search,
            json!({
                "title": "Search HZR Workspace",
                "description": "Find code in this repository through the one canonical HZR index. \
            Use semantic for intent or concepts, exact for literal symbols and error text, and auto \
            when either strategy is acceptable. Results may report an exact fallback while the \
            semantic index warms.",
                "inputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "query": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Intent or exact pattern to find.",
                        },
                        "path": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Optional path inside the fixed workspace used to narrow the search; it cannot widen scope.",
                        },
                        "mode": {
                            "type": "string",
                            "enum": ["auto", "semantic", "exact"],
                            "default": "auto",
                            "description": "semantic searches by intent; exact preserves a literal pattern; auto selects or safely degrades.",
                        },
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 50,
                            "default": 10,
                            "description": "Maximum search hits returned.",
                        },
                        "paginate": {"type":"boolean", "default":false, "description":"Capture up to 100 immutable hits for stable pagination; default search does not prefetch."},
                        "cursor": {"type":"string", "minLength":1, "maxLength":128, "x-maxUtf8Bytes":128, "description":"Continue the same snapshot/query/scope/options/page size without re-searching."},
                        "include_content": {
                            "type": "boolean",
                            "default": false,
                            "description": "Include bounded matching snippets when true. Keep false for file discovery.",
                        },
                    },
                    "required": ["query"],
                },
                "outputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "query": {"type": "string"},
                        "path": {"type": "string"},
                        "page": {
                            "type": "object", "additionalProperties": false,
                            "properties": {
                                "snapshot_id":{"type":"string"},
                                "offset":{"type":"integer","minimum":0},
                                "available_hits":{"type":"integer","minimum":0},
                                "snapshot_complete":{"type":"boolean"},
                                "next_cursor":{"type":["string","null"]},
                                "expires_at_ms":{"type":"integer","minimum":0}
                            },
                            "required":["snapshot_id","offset","available_hits","snapshot_complete","next_cursor","expires_at_ms"]
                        },
                        "total_hits": {"type": "integer", "minimum": 0},
                        "shown_hits": {"type": "integer", "minimum": 0},
                        "scanned_files": {"type": "integer", "minimum": 0},
                        "skipped_large": {"type": "integer", "minimum": 0},
                        "skipped_binary": {"type": "integer", "minimum": 0},
                        "hits": {"type": "array", "items": search_hit_schema()},
                        "effective_mode": {"type": "string", "enum": ["auto", "semantic", "exact"]},
                        "strategy": {
                            "type": "string",
                            "enum": [
                                "fork_rgai_adaptive",
                                "fork_rgai_builtin",
                                "fork_rgai_grepai",
                                "fork_rgai_ripgrep",
                                "fork_rgai_files"
                            ]
                        },
                        "fallback_code": {
                            "type": "string",
                            "enum": ["legacy_index_requires_migration", "semantic_index_unavailable", "grepai_unavailable", "ripgrep_unavailable"]
                        },
                        // 0.11.2: the daemon always reports the index generation it searched;
                        // the strict contract rejected every hzr_search call until it was declared.
                        "index_generation": {"type": "string"},
                        "fallback_reason": {"type": "string"},
                        "next_step": {"type": "string"},
                    },
                    "required": ["query", "path", "total_hits", "shown_hits", "scanned_files", "skipped_large", "skipped_binary", "hits", "effective_mode", "strategy"],
                },
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "openWorldHint": false,
                },
            }),
        ),
        ToolDefinition::new(
            ToolKind::ContextPlan,
            json!({
                "title": "Plan HZR Context",
                "description": "Build one bounded graph-first evidence plan for unfamiliar, \
            architectural or cross-cutting work. It fuses structural code candidates, the canonical \
            HZR search index and durable memory, returning selected files, contents, token budget, \
            provenance and explicit degradation warnings.",
                "inputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "max_tokens": {"type": "integer", "minimum": 1, "maximum": 1_000_000},
                        "no_memory": {"type": "boolean", "default": false},
                        "intent": {
                            "type": "string",
                            "minLength": 1,
                            "description": "The exact task or architectural question to gather evidence for.",
                        },
                        "path": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Optional path inside the fixed workspace used to narrow planning.",
                        },
                        "topic": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": 64,
                            "pattern": "^[a-z0-9]+(?:-[a-z0-9]+)*$",
                            "description": "Optional project-memory kind used to narrow durable context.",
                        },
                        "search_limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 50,
                            "default": 10,
                            "description": "Maximum code candidates before fusion.",
                        },
                        "memory_limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 50,
                            "default": 5,
                            "description": "Maximum project-memory candidates before fusion.",
                        },
                    },
                    "required": ["intent"],
                },
                "outputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "pack": context_pack_schema(),
                        "contents": {"type": "object", "additionalProperties": {"type": "string"}},
                        "warnings": {
                            "type": "array",
                            "items": strict_object(
                                json!({
                                    "code": {"type": "string", "enum": ["planner_fallback", "planner_unavailable", "search_degraded", "search_unavailable", "memory_unavailable", "content_unavailable", "outline_unavailable", "warnings_truncated"]},
                                    "message": {"type": "string"}
                                }),
                                &["code", "message"]
                            )
                        },
                        "planner": strict_object(
                            json!({
                                "pipeline_version": nullable_string(),
                                "semantic_backend_used": nullable_string(),
                                "graph_candidate_count": {"type": ["integer", "null"], "minimum": 0},
                                "semantic_hit_count": {"type": ["integer", "null"], "minimum": 0},
                                "candidates_total": {"type": "integer", "minimum": 0},
                                "candidates_selected": {"type": "integer", "minimum": 0},
                                "estimated_tokens_used": {"type": "integer", "minimum": 0},
                                "token_budget": {"type": "integer", "minimum": 0}
                            }),
                            &["pipeline_version", "semantic_backend_used", "graph_candidate_count", "semantic_hit_count", "candidates_total", "candidates_selected", "estimated_tokens_used", "token_budget"]
                        ),
                    },
                    "required": ["pack", "contents", "warnings"],
                },
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "openWorldHint": false,
                },
            }),
        ),
        ToolDefinition::new(
            ToolKind::Codec,
            json!({
                "title": "Compile an HZR Response-Density Contract",
                "description": "Evaluation tool, not a default step: a transform applied after \
            generation cannot refund tokens already emitted. Removes exact duplicate paragraphs \
            while protecting code, commands, paths, identifiers, errors, numbers and URLs; it \
            never rewords, so unique text returns byte-identical. Use profile \"shadow\" to \
            measure the counterfactual without changing text. It never earns provider-billed credit.",
                "inputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "content": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Prose to transform; code, paths, flags, URLs, hashes and versions are protected.",
                        },
                        "fidelity": {
                            "type": "string",
                            "enum": ["exact", "lossless_structural", "semantic", "summary"],
                            "default": "semantic",
                            "description": "exact returns the input untouched.",
                        },
                        "risk": {
                            "type": "string",
                            "enum": ["low", "medium", "high", "irreversible"],
                            "default": "low",
                            "description": "high and irreversible force full detail.",
                        },
                        "profile": {
                            "type": "string",
                            "enum": ["off", "safe", "adaptive", "compact", "shadow"],
                            "default": "adaptive",
                            "description": "shadow measures without changing content.",
                        },
                    },
                    "required": ["content"],
                },
                "outputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "content": {"type": "string"},
                        "changed": {"type": "boolean"},
                        "profile": {"type": "string"},
                        "coverage_state": {
                            "type": "string",
                            "enum": ["applied", "shadow_measured", "instructed", "unavailable"]
                        },
                        "global_response_replacement_confirmed": {"type": "boolean"},
                        "estimated_token_credit_eligible": {"type": "boolean"},
                        "protected_spans": {
                            "type": "array",
                            "items": strict_object(
                                json!({
                                    "start": {"type": "integer", "minimum": 0},
                                    "end": {"type": "integer", "minimum": 0},
                                    "kind": {"type": "string"}
                                }),
                                &["start", "end", "kind"]
                            )
                        },
                        "counterfactual": {
                            "type": "object",
                            "additionalProperties": false,
                            "description": "Shadow profile only.",
                            "properties": {
                                "input_bytes": {"type": "integer", "minimum": 0},
                                "output_bytes": {"type": "integer", "minimum": 0},
                                "saved_bytes": {"type": "integer", "minimum": 0},
                                "would_change": {"type": "boolean"},
                            },
                            "required": ["input_bytes", "output_bytes", "saved_bytes", "would_change"],
                        },
                    },
                    "required": [
                        "content", "changed", "profile", "protected_spans", "coverage_state",
                        "global_response_replacement_confirmed", "estimated_token_credit_eligible"
                    ],
                },
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "openWorldHint": false,
                },
            }),
        ),
        ToolDefinition::new(
            ToolKind::Read,
            json!({
                "title": "Read through HZR",
                "description": "Read exact files under one shared token budget. Use paths for a batch; complete/next_line distinguish full source from ranges. Expand with from and expected_sha256 to reject changed sources. outline uses the structural fork response.",
                "inputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "path": {"type": "string", "minLength": 1, "maxLength": MCP_PATH_MAX_BYTES, "x-maxUtf8Bytes": MCP_PATH_MAX_BYTES},
                        "paths": {"type": "array", "minItems": 1, "maxItems": 32, "items": {"type": "string", "minLength": 1, "maxLength": MCP_PATH_MAX_BYTES, "x-maxUtf8Bytes": MCP_PATH_MAX_BYTES}},
                        "max_tokens": {"type": "integer", "minimum": 1024, "maximum": 48_000, "default": 8192},
                        "expected_sha256": {"type": "string", "minLength": 64, "maxLength": 64},
                        "context_epoch": {"type": "string", "minLength": 1, "maxLength": 128, "description": "Advisory read-cost episode; change after compaction, fork or resume. Never suppresses requested content."},
                        "session_id": {"type": "string", "minLength": 1, "maxLength": 256},
                        "outline": {"type": "boolean", "default": false},
                        "from": {"type": "integer", "minimum": 1, "maximum": 4_194_304},
                        "to": {"type": "integer", "minimum": 1, "maximum": 4_194_304},
                        "max_lines": {"type": "integer", "minimum": 1, "maximum": 4_194_304}
                    },
                    "required": [],
                    "anyOf": [{"required": ["path"], "not": {"required": ["paths"]}}, {"required": ["paths"], "not": {"required": ["path"]}}],
                    "allOf": [
                        {"if": {"required": ["context_epoch"]}, "then": {"required": ["session_id"]}},
                        {"if": {"properties": {"outline": {"const": true}}, "required": ["outline"]}, "then": {"required": ["path"], "not": {"anyOf": [{"required": ["max_tokens"]}, {"required": ["expected_sha256"]}, {"required": ["context_epoch"]}]}}}
                    ]
                },
                "outputSchema": {"type": "object", "anyOf": [fork_result_schema("content", json!({"type": "string"})), read_result_schema()]},
                "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": false}
            }),
        ),
        ToolDefinition::new(
            ToolKind::Write,
            json!({
                "title": "Write through HZR",
                "description": "Apply an atomic patch or non-overwriting create through daemon-owned fork-core. Patch always uses CAS with two bounded retries and returns the typed write receipt.",
                "inputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "operation": {"type": "string", "enum": ["patch", "create"]},
                        "path": {"type": "string", "minLength": 1, "maxLength": MCP_PATH_MAX_BYTES, "x-maxUtf8Bytes": MCP_PATH_MAX_BYTES},
                        "old": {"type": "string", "minLength": 1, "maxLength": MCP_PATCH_BLOCK_MAX_BYTES, "x-maxUtf8Bytes": MCP_PATCH_BLOCK_MAX_BYTES},
                        "new": {"type": "string", "maxLength": MCP_PATCH_BLOCK_MAX_BYTES, "x-maxUtf8Bytes": MCP_PATCH_BLOCK_MAX_BYTES},
                        "content": {"type": "string", "maxLength": MCP_CREATE_CONTENT_MAX_BYTES, "x-maxUtf8Bytes": MCP_CREATE_CONTENT_MAX_BYTES},
                        "cas": {"type": "boolean", "const": true, "default": true}
                    },
                    "required": ["operation", "path"],
                    "allOf": [
                        {
                            "if": {"properties": {"operation": {"const": "patch"}}},
                            "then": {"required": ["old", "new"], "not": {"required": ["content"]}}
                        },
                        {
                            "if": {"properties": {"operation": {"const": "create"}}},
                            "then": {"required": ["content"], "not": {"anyOf": [{"required": ["old"]}, {"required": ["new"]}]}}
                        }
                    ]
                },
                "outputSchema": fork_result_schema("receipt", json!({"type": "object"})),
                "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false}
            }),
        ),
        ToolDefinition::new(
            ToolKind::Exec,
            json!({
                "title": "Execute through HZR Policy",
                "description": "Run or start durable commands; wait/cancel by stable operation_id. Replies contain bounded text, not spill paths. Use output with stream/offset/expected_sha256 for exact continuation; after_revision avoids repeated results.",
                "inputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "action": {"type": "string", "enum": ["run", "start", "wait", "cancel", "output"], "default": "run"},
                        "operation_id": {"type": "string", "minLength": 1, "maxLength": 128},
                        "wait_ms": {"type": "integer", "minimum": 0, "maximum": 10_000},
                        "after_revision": {"type": "integer", "minimum": 0},
                        "max_output_bytes": {"type": "integer", "minimum": 1024, "maximum": 8_388_608, "default": 65_536},
                        "stream": {"type": "string", "enum": ["stdout", "stderr"], "default": "stdout"},
                        "offset": {"type": "integer", "minimum": 0},
                        "max_bytes": {"type": "integer", "minimum": 1, "maximum": 262_144, "default": 32_768},
                        "expected_sha256": {"type": "string", "pattern": "^[0-9a-f]{64}$"},
                        "command": {"type": "string", "minLength": 1},
                        "timeout_ms": {"type": "integer", "minimum": 1, "maximum": MCP_EXEC_TIMEOUT_MAX_MS}
                    },
                    "required": [],
                    "allOf": [
                        {"if": {"properties": {"action": {"const": "run"}}}, "then": {"not": {"required": ["operation_id"]}}},
                        {"if": {"properties": {"action": {"enum": ["run", "start"]}}}, "then": {"required": ["command"]}},
                        {"if": {"required": ["action"], "properties": {"action": {"enum": ["start", "wait", "cancel", "output"]}}}, "then": {"required": ["operation_id"]}},
                        {"if": {"required": ["action"], "properties": {"action": {"enum": ["wait", "cancel"]}}}, "then": {"not": {"anyOf": [{"required": ["command"]}, {"required": ["timeout_ms"]}]}}},
                        {"if": {"anyOf": [{"required": ["wait_ms"]}, {"required": ["after_revision"]}, {"required": ["max_output_bytes"]}]}, "then": {"required": ["action"], "properties": {"action": {"enum": ["wait", "cancel"]}}}},
                        {"if": {"anyOf": [{"required": ["stream"]}, {"required": ["offset"]}, {"required": ["max_bytes"]}, {"required": ["expected_sha256"]}]}, "then": {"required": ["action"], "properties": {"action": {"const": "output"}}}},
                        {"if": {"required": ["action"], "properties": {"action": {"const": "output"}}}, "then": {"not": {"anyOf": [{"required": ["command"]}, {"required": ["timeout_ms"]}, {"required": ["wait_ms"]}, {"required": ["after_revision"]}, {"required": ["max_output_bytes"]}]}}}
                    ]
                },
                "outputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "operation_id": {"type": "string"},
                        "state": {"type": "string", "enum": ["running", "completed", "cancelled", "interrupted", "failed"]},
                        "revision": {"type": "integer", "minimum": 0},
                        "delivery": {"type": "object", "additionalProperties": false, "required": ["unchanged", "output_omitted", "required_bytes"], "properties": {"unchanged": {"type": "boolean"}, "output_omitted": {"type": "boolean"}, "required_bytes": {"type": "integer", "minimum": 0}, "projection": {"const": "bounded_text"}}},
                        "error": {"type": ["object", "null"]},
                        "outcome": {"type": ["string", "object", "null"]},
                        "result": {"type": "object"},
                        "disposition": {"type": "object"},
                        "stream": {"type": "string", "enum": ["stdout", "stderr"]},
                        "offset": {"type": "integer", "minimum": 0},
                        "next_offset": {"type": ["integer", "null"], "minimum": 0},
                        "total_bytes": {"type": "integer", "minimum": 0},
                        "stored_bytes": {"type": "integer", "minimum": 0},
                        "source_sha256": {"type": "string"},
                        "capture_truncated": {"type": "boolean"},
                        "complete": {"type": "boolean"},
                        "encoding": {"type": "string", "enum": ["utf8", "hex"]},
                        "content": {"type": "string"}
                    },
                    "anyOf": [{"required": ["outcome"]}, {"required": ["operation_id", "state", "revision"]}, {"required": ["operation_id", "stream", "content", "revision"]}]
                },
                "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": true}
            }),
        ),
        ToolDefinition::new(
            ToolKind::Observability,
            json!({
                "title": "Observe HZR Health",
                "description": "Return the daemon's typed health, engine state, capabilities and exact bound workspace without scraping CLI or UI text.",
                "inputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object", "additionalProperties": false, "properties": {}, "required": []
                },
                "outputSchema": health_schema(),
                "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": false}
            }),
        ),
        ToolDefinition::new(
            ToolKind::Doctor,
            json!({
                "title": "Diagnose HZR Desired State",
                "description": "Run the typed desired-state doctor for the exact MCP workspace, including ownership, binding, ledger and engine checks.",
                "inputSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object", "additionalProperties": false, "properties": {}, "required": []
                },
                "outputSchema": doctor_schema(),
                "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": false}
            }),
        ),
    ]
}

static TOOL_DEFINITIONS: LazyLock<Vec<ToolDefinition>> = LazyLock::new(|| {
    let definitions = raw_tool_definitions();
    let mut names = BTreeSet::new();
    for definition in &definitions {
        let name = definition.wire["name"]
            .as_str()
            .expect("internal MCP definition has a name");
        assert_eq!(name, definition.name());
        assert!(names.insert(name), "duplicate internal MCP tool: {name}");
        assert!(definition.wire.get("inputSchema").is_some());
        assert!(definition.wire.get("outputSchema").is_some());
    }
    definitions
});

fn tool_definition_registry() -> &'static [ToolDefinition] {
    TOOL_DEFINITIONS.as_slice()
}

pub(super) fn tool_definitions() -> Vec<Value> {
    tool_definition_registry()
        .iter()
        .map(|definition| definition.wire.clone())
        .collect()
}

pub(super) fn validate_tool_input(name: &str, value: &Value) -> Result<(), String> {
    validate_tool_payload(name, "inputSchema", value)
}

pub(super) fn validate_tool_output(name: &str, value: &Value) -> Result<(), String> {
    validate_tool_payload(name, "outputSchema", value)
}

fn validate_tool_payload(name: &str, schema_key: &str, value: &Value) -> Result<(), String> {
    let definition = tool_definition_registry()
        .iter()
        .find(|definition| definition.name() == name)
        .ok_or_else(|| format!("unknown tool: {name}"))?;
    validate_schema(&definition.wire[schema_key], value, name)
}

fn validate_schema(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    if let Some(options) = schema.get("anyOf").and_then(Value::as_array) {
        if !options
            .iter()
            .any(|option| validate_schema(option, value, path).is_ok())
        {
            return Err(format!("{path} matched no allowed schema branch"));
        }
    }
    if let Some(expected) = schema.get("const") {
        if expected != value {
            return Err(format!("{path} must equal {expected}"));
        }
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        if !values.contains(value) {
            return Err(format!("{path} is outside the advertised enum"));
        }
    }
    if let Some(kind) = schema.get("type") {
        let kinds = kind
            .as_array()
            .cloned()
            .unwrap_or_else(|| vec![kind.clone()]);
        let matches = kinds.iter().any(|kind| match kind.as_str() {
            Some("object") => value.is_object(),
            Some("array") => value.is_array(),
            Some("string") => value.is_string(),
            Some("integer") => value.as_i64().is_some() || value.as_u64().is_some(),
            Some("number") => value.is_number(),
            Some("boolean") => value.is_boolean(),
            Some("null") => value.is_null(),
            _ => false,
        });
        if !matches {
            return Err(format!("{path} has the wrong JSON type"));
        }
    }
    if let Some(number) = value.as_f64() {
        if let Some(minimum) = schema.get("minimum").and_then(Value::as_f64) {
            if number < minimum {
                return Err(format!("{path} is below the advertised minimum"));
            }
        }
        if let Some(maximum) = schema.get("maximum").and_then(Value::as_f64) {
            if number > maximum {
                return Err(format!("{path} exceeds the advertised maximum"));
            }
        }
    }
    if let Some(text) = value.as_str() {
        if let Some(maximum) = schema.get("x-maxUtf8Bytes").and_then(Value::as_u64) {
            if text.len() as u64 > maximum {
                return Err(format!("{path} exceeds the advertised UTF-8 byte limit"));
            }
        }
        let character_count = text.chars().count() as u64;
        if let Some(minimum) = schema.get("minLength").and_then(Value::as_u64) {
            if character_count < minimum {
                return Err(format!("{path} is shorter than the advertised minimum"));
            }
        }
        if let Some(maximum) = schema.get("maxLength").and_then(Value::as_u64) {
            if character_count > maximum {
                return Err(format!("{path} exceeds the advertised maximum length"));
            }
        }
        if schema.get("pattern").and_then(Value::as_str) == Some("^[a-z0-9]+(?:-[a-z0-9]+)*$")
            && !is_kebab_case(text)
        {
            return Err(format!("{path} does not match the advertised pattern"));
        }
    }
    if let Some(items) = value.as_array() {
        if let Some(minimum) = schema.get("minItems").and_then(Value::as_u64) {
            if (items.len() as u64) < minimum {
                return Err(format!("{path} contains too few items"));
            }
        }
        if let Some(maximum) = schema.get("maxItems").and_then(Value::as_u64) {
            if items.len() as u64 > maximum {
                return Err(format!("{path} contains too many items"));
            }
        }
        if let Some(item_schema) = schema.get("items") {
            for (index, item) in items.iter().enumerate() {
                validate_schema(item_schema, item, &format!("{path}[{index}]"))?;
            }
        }
    }
    if let Some(object) = value.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(key) {
                    return Err(format!("{path} is missing required property `{key}`"));
                }
            }
        }
        let properties = schema.get("properties").and_then(Value::as_object);
        for (key, child) in object {
            if let Some(child_schema) = properties.and_then(|properties| properties.get(key)) {
                validate_schema(child_schema, child, &format!("{path}.{key}"))?;
            } else if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
                return Err(format!("{path} contains unknown property `{key}`"));
            } else if let Some(additional) = schema
                .get("additionalProperties")
                .filter(|additional| additional.is_object())
            {
                validate_schema(additional, child, &format!("{path}.{key}"))?;
            }
        }
    }
    if let Some(negated) = schema.get("not") {
        if validate_schema(negated, value, path).is_ok() {
            return Err(format!("{path} matches a forbidden schema branch"));
        }
    }
    if let Some(parts) = schema.get("allOf").and_then(Value::as_array) {
        for part in parts {
            if let Some(condition) = part.get("if") {
                if validate_schema(condition, value, path).is_ok() {
                    if let Some(consequence) = part.get("then") {
                        validate_schema(consequence, value, path)?;
                    }
                }
            } else {
                validate_schema(part, value, path)?;
            }
        }
    }
    Ok(())
}

fn is_kebab_case(value: &str) -> bool {
    !value.is_empty()
        && value.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use serde::Deserialize;

    #[derive(Deserialize)]
    struct CapabilityContract {
        mcp_tools: Vec<CapabilityTool>,
    }

    #[derive(Deserialize)]
    struct CapabilityTool {
        name: String,
    }

    #[test]
    fn acceptance_gate_mcp_inventory_matches_agent_capability_ssot() {
        let contract: CapabilityContract = serde_json::from_str(include_str!(
            "../../../../contracts/agent-capabilities.json"
        ))
        .expect("capability contract");
        let mut expected = contract
            .mcp_tools
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>();
        let mut actual = super::tool_definitions()
            .into_iter()
            .map(|tool| {
                tool.get("name")
                    .and_then(serde_json::Value::as_str)
                    .expect("MCP tool name")
                    .to_owned()
            })
            .collect::<Vec<_>>();
        expected.sort();
        actual.sort();

        assert_eq!(actual, expected);
    }

    #[test]
    fn acceptance_gate_advertised_input_schema_is_the_runtime_parser_contract() {
        for definition in super::tool_definitions() {
            let name = definition["name"].as_str().expect("tool name");
            let schema = &definition["inputSchema"];
            super::tool_contract(name).expect("tool handler contract");
            let mut sample = sample_input(name);
            let advertised = super::validate_tool_input(name, &sample);
            assert!(
                advertised.is_ok(),
                "advertised sample for {name} failed: {advertised:?}"
            );

            sample
                .as_object_mut()
                .expect("sample object")
                .insert("schema_drift".to_owned(), serde_json::json!(true));
            assert!(
                super::validate_tool_input(name, &sample).is_err(),
                "{name} accepted an unadvertised field"
            );

            let properties = schema["properties"].as_object().expect("properties");
            for key in properties.keys() {
                let mut wrong_type = sample_input(name);
                wrong_type
                    .as_object_mut()
                    .expect("sample object")
                    .insert(key.clone(), serde_json::Value::Null);
                assert!(
                    super::validate_tool_input(name, &wrong_type).is_err(),
                    "{name}.{key} accepted a type excluded by tools/list"
                );
            }
            for required in schema["required"]
                .as_array()
                .expect("required")
                .iter()
                .map(|value| value.as_str().expect("required field"))
            {
                let mut missing = sample_input(name);
                missing
                    .as_object_mut()
                    .expect("sample object")
                    .remove(required);
                assert!(
                    super::validate_tool_input(name, &missing).is_err(),
                    "{name} accepted missing required field {required}"
                );
            }
            assert_eq!(schema["additionalProperties"], false);
        }
    }

    #[expect(
        clippy::panic,
        reason = "fixture must fail loudly when an advertised tool has no sample"
    )]
    fn sample_input(name: &str) -> serde_json::Value {
        match name {
            "hzr_memory_recall" => serde_json::json!({
                "query":"decision", "topic":"architecture", "keyword":"ledger",
                "limit":1, "scope":"project"
            }),
            "hzr_memory_store" => serde_json::json!({
                "topic":"architecture", "content":"durable", "importance":"high",
                "keywords":["ledger"], "scope":"project"
            }),
            "hzr_memory_forget" => serde_json::json!({"id":"memory-1", "scope":"project"}),
            "hzr_memory_update" => serde_json::json!({
                "id":"memory-1", "content":"replacement", "importance":"medium",
                "keywords":["ledger"], "scope":"project"
            }),
            "hzr_memory_prune" => {
                serde_json::json!({"threshold":0.2, "dry_run":true, "scope":"project"})
            }
            "hzr_memory_get" => serde_json::json!({"id": "memory-1", "scope": "project"}),
            "hzr_search" => serde_json::json!({
                "query":"Ledger", "path":"crates", "mode":"exact", "limit":1,
                "include_content":true
            }),
            "hzr_context_plan" => serde_json::json!({
                "intent":"trace ledger", "path":"crates", "topic":"architecture",
                "search_limit":1, "memory_limit":1
            }),
            "hzr_codec" => serde_json::json!({
                "content":"text", "fidelity":"exact", "risk":"low", "profile":"safe"
            }),
            "hzr_read" => serde_json::json!({
                "path":"src/lib.rs", "outline":false, "from":1, "to":1, "max_lines":1
            }),
            "hzr_write" => serde_json::json!({
                "operation":"patch", "path":"src/lib.rs", "old":"old", "new":"new",
                "cas":true
            }),
            "hzr_exec" => serde_json::json!({"command":"pwd", "timeout_ms":1}),
            "hzr_observability" | "hzr_doctor" => serde_json::json!({}),
            other => panic!("missing sample for {other}"),
        }
    }

    #[test]
    fn acceptance_gate_mcp_descriptions_are_unique_and_schema_is_bounded() {
        // Include exact memory retrieval, bounded reads, and durable execution contracts.
        // Keep the complete wire inventory below 32 KiB rather than dropping safety fields.
        const MAX_TOOL_SCHEMA_BYTES: usize = 32 * 1024;

        let definitions = super::tool_definitions();
        let encoded = serde_json::to_vec(&serde_json::json!({"tools": &definitions}))
            .expect("complete tools/list result serializes");
        assert!(
            encoded.len() <= MAX_TOOL_SCHEMA_BYTES,
            "MCP tool schema is {} bytes; budget is {MAX_TOOL_SCHEMA_BYTES}",
            encoded.len()
        );
        let descriptions = definitions
            .iter()
            .map(|definition| {
                definition
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .expect("every MCP tool has a description")
            })
            .collect::<Vec<_>>();
        assert_eq!(
            descriptions.iter().copied().collect::<HashSet<_>>().len(),
            descriptions.len(),
            "MCP tools must not duplicate top-level descriptions"
        );
    }

    #[test]
    fn tool_validation_reuses_one_schema_registry() {
        let first = super::tool_definition_registry();
        for _ in 0..100 {
            super::validate_tool_input("hzr_observability", &serde_json::json!({}))
                .expect("valid observability input");
        }
        let second = super::tool_definition_registry();
        assert!(std::ptr::eq(first, second));
    }
}
