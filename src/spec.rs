//! The wire contract is data. Keep validation and tools/list on the same schema.
use serde_json::{json, Value};

pub fn extend(tools: &mut Vec<Value>) {
    if crate::compact_mode() || cfg!(test) {
        tools.push(json!({"name":"preflight","description":"Inspect edit capability without authorizing any write.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["cwd","files"],"properties":{
                "cwd":{"type":"string","minLength":3},"files":{"type":"array","minItems":1,"maxItems":24,
                "items":{"type":"object","additionalProperties":false,"required":["path"],
                "properties":{"path":{"type":"string","minLength":1,"maxLength":768}}}}}}}));
        tools.push(json!({"name":"check_call","description":"Validate a compact call without dispatch.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["target","arguments"],"properties":{
                "target":{"type":"string","enum":["read","run","wait","edit","graph","plan","task","stats"]},
                "arguments":{"type":"object","additionalProperties":true}}}}));
    }
    for t in tools.iter_mut() {
        match t["name"].as_str().unwrap_or("") {
            "read_files" | "inspect_files" | "search_files" | "edit_snapshot" | "run_short"
            | "start_long" => {
                t["inputSchema"]["properties"]["focus_reason"] = json!({"type":"string","minLength":3,"maxLength":1024,
                    "description":"All reads count. Prefer exact ranges. Necessary review only: final:gap | action | pass criterion."});
            }
            "plan_tasks" => {
                let p = &mut t["inputSchema"]["properties"]["tasks"]["items"]["properties"];
                for k in ["depends_on", "interfaces"] {
                    p[k] = json!({"type":"array","items":{"type":"string"},"maxItems":128});
                }
                p["status"] =
                    json!({"type":"string","enum":["pending","done","failed","blocked","running"]});
                t["description"]=json!("Group files by owner. Optional depends_on, interfaces and status enable scheduling. Only ready IDs can start.");
            }
            _ => (),
        }
    }
    for t in tools.iter_mut() {
        if matches!(t["name"].as_str(), Some("start_long" | "run_short")) {
            let p = &mut t["inputSchema"]["properties"];
            p["heavy"] = json!({"type":"boolean","description":"Request admission as heavy work. Cannot override automatic detection."});
            p["memory_mb"] = json!({"type":"integer","minimum":1,"maximum":65536,"description":"Estimated peak memory demand in MiB."});
        }
    }
    let short = tools.iter().find(|t| t["name"] == "run_short").unwrap();
    let fields = &short["inputSchema"]["properties"];
    let item = json!({
        "type":"object","additionalProperties":false,"required":["command"],
        "properties":{
            "command":{"type":"string","minLength":1,"maxLength":16000},
            "shell":fields["shell"],
            "heavy":fields["heavy"],"memory_mb":fields["memory_mb"],
            "focus_reason":fields["focus_reason"],
            "timeout_ms":{"anyOf":[{"type":"integer","minimum":100,"maximum":10000},{"type":"null"}]}
        }
    });
    tools.push(json!({
        "name":"run_batch",
        "description":"Run 1..4 independent commands concurrently in one absolute cwd. Results follow input order. Check each exit_code or resume its job_id.",
        "inputSchema":{"type":"object","additionalProperties":false,"required":["cwd","commands"],
            "properties":{
                "cwd":{"type":"string","minLength":3},
                "task_id":{"type":"string"},"revision":{"type":"integer","minimum":1},
                "ids":{"type":"array","items":{"type":"string"},"maxItems":4,"minItems":1},
                "commands":{"type":"array","minItems":1,"maxItems":4,"items":item}
            }}
    }));
    tools.push(json!({
        "name":"cancel_job","description":"Cancel your own job on this connection.",
        "inputSchema":{"type":"object","additionalProperties":false,"required":["job_id"],
            "properties":{"job_id":{"type":"string","minLength":1,"maxLength":128}}}
    }));
    let more: Vec<Value> = serde_json::from_str(EXTENSIONS).expect("embedded tool definitions");
    tools.extend(more);
    tools.push(json!({"name":"wait_for","description":"Wait until any job ends, file appears, job log contains literal text, or process exits. One shared deadline (default 10s).",
        "inputSchema":{"type":"object","additionalProperties":false,"properties":{
        "cwd":{"type":"string"},"file":{"type":"string","minLength":1,"maxLength":360,"description":"Relative to cwd."},
        "file_baseline":{"type":"boolean"},"changed_from":{"type":"string","minLength":1,"maxLength":128},"nonempty":{"type":"boolean"},
        "newer_than_ms":{"type":"integer","minimum":0,"description":"Require file mtime after Unix timestamp in milliseconds."},
        "stable_ms":{"type":"integer","minimum":0,"maximum":120000,"description":"Require unchanged size and mtime for this interval."},
        "pid":{"type":"integer","minimum":1,"maximum":4294967295u64},
        "job_id":{"type":"string","minLength":1,"maxLength":128},
        "wait_ms":{"type":"integer","minimum":0,"maximum":120000},
        "log":{"type":"object","required":["job_id","search"],"additionalProperties":false,"properties":{
        "job_id":{"type":"string","minLength":1,"maxLength":128},"search":{"type":"string","minLength":1,"maxLength":4096},
        "stream":{"type":"string","enum":["stdout","stderr"]},"offset":{"type":"integer","minimum":0}}}
        }}}));
    for t in tools {
        let name = t["name"].as_str().unwrap_or_default().to_owned();
        if matches!(name.as_str(), "read_files" | "inspect_files") {
            if let Some(desc) = t["description"].as_str() {
                t["description"] = json!(format!(
                    "{desc} Eligible Git source reads return a version for batch_edit on this connection."
                ));
            }
        }
        let p = &mut t["inputSchema"]["properties"];
        if matches!(
            name.as_str(),
            "read_files"
                | "inspect_files"
                | "search_files"
                | "parallel_batch"
                | "execute_pipeline"
                | "edit_snapshot"
                | "context_pack"
        ) {
            p["agent_id"] = json!({"type":"string","minLength":1,"maxLength":128,"description":"Stable reader ID when agents share a connection."});
        }
        if matches!(
            name.as_str(),
            "job" | "read_files" | "inspect_files" | "search_files"
        ) {
            p["max_chars"] = json!({"type":"integer","minimum":8,"maximum":1048576,"description":"Bound previews within native limits. Check truncated."});
        }
        if name == "search_files" {
            p["paths"] = json!({"type":"array","minItems":1,"maxItems":32,"items":{"type":"string","minLength":1,"maxLength":1024},"description":"Only these project-relative files or directories, intersected with base and globs."});
        }
        match name.as_str() {
            "inspect_files"=> p["compact"]=json!({"type":"boolean","description":"List paths only. Directories end with /."}),
            "batch_edit"=>{
                t["description"]=json!("Apply 1..48 ordered unique old/new edits with a version from read_files, inspect_files or edit_snapshot on this connection at the same Git root. Use edit_snapshot for new files or a missing or stale version. Empty old creates a missing file. preview=true checks only. verified=true includes disk readback. Review conflicts before retrying.");
            }
            "edit_snapshot"=>{
                p["inspect"]["properties"]["compact"]=json!({"type":"boolean"});
                t["description"]=json!("Snapshot 1..24 assigned UTF-8 source files in a permitted Git root. Use absolute cwd and relative paths, then batch_edit on the same connection.");
            }
            "parallel_batch"=>p["items"]["items"]["properties"]["args"]["properties"]["compact"]=json!({"type":"boolean"}),
            "collect_jobs" | "job" => {
                p["wait_ms"]["minimum"]=json!(0);
                p["background"]=json!({"type":"boolean","description":"Opt into a background ticket on Codex for job/collect_jobs."});
                p["auto_renew"]=json!({"type":"boolean","description":"Renew background watch up to 30 min. Defaults on for wait_ms >=120000. Does not extend original command timeout."});
                p["wait_ms"]["maximum"]=json!(600000);
                if name=="job" {
                    p["action"]["enum"]=json!(["status","cancel","log"]);
                    p["cursor"]=json!({"type":"object","additionalProperties":false,"description":"Pass {} for incremental output, then send the returned cursor.","properties":{"stdout":{"type":"integer","minimum":0},"stderr":{"type":"integer","minimum":0}}});
                    p["stream"]=json!({"type":"string","enum":["stdout","stderr"]});
                    p["offset"]=json!({"type":"integer","minimum":0});
                    p["length"]=json!({"type":"integer","minimum":1,"maximum":65536});
                    p["search"]=json!({"type":"string","minLength":1,"maxLength":4096});
                    t["description"]=json!("Wait or cancel by job_id. action=log pages stdout or stderr by UTF-8 byte offset, with optional literal search.");
                }
            }
            "start_long"=> t["description"]=json!("Queue a command once. Use job_id for status, logs and cancellation. timeout_s applies after admission."),
            "run_short"=> {
                p["background_timeout_s"]=json!({"type":"integer","minimum":1,"maximum":3600,"description":"Hard runtime limit including foreground time, default 600s."});
                t["description"]=json!("Run once. timeout_ms limits foreground wait. If running, use returned job_id. Never resubmit pending work.");
            }
            _=>()
        }
    }
}

const EXTENSIONS: &str = r##"[
  {
    "name": "graph_lookup",
    "description": "Find static symbols and relations. Pass cwd for automatic local Graphify discovery. If omitted, use configured or launch workspace.",
    "inputSchema": {
      "type": "object",
      "required": [
        "query"
      ],
      "additionalProperties": false,
      "properties": {
        "cwd": {"type":"string","minLength":3,"maxLength":1024},
        "query": {
          "type": "string",
          "minLength": 1,
          "maxLength": 120
        },
        "scope": {
          "type": "string",
          "maxLength": 512
        },
        "limit": {
          "type": "integer",
          "minimum": 1,
          "maximum": 100
        }
      }
    }
  },
  {
    "name": "context_pack",
    "description": "Locate exact symbols and collect bounded source excerpts. Optional external symbol overview when configured.",
    "inputSchema": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "cwd",
        "query"
      ],
      "properties": {
        "cwd": {
          "type": "string",
          "description": "Absolute Windows project directory"
        },
        "query": {
          "type": "string",
          "minLength": 1,
          "maxLength": 120
        },
        "scope": {
          "type": "string",
          "description": "Relative directory, optionally game-relative in the drift project"
        },
        "path": {
          "type": "string",
          "description": "Exact relative file to constrain hits"
        },
        "symbols": {
          "type": "boolean",
          "default": false
        },
        "max_chars": {
          "type": "integer",
          "minimum": 1200,
          "maximum": 12000,
          "default": 5400
        }
      }
    }
  },
  {
    "name": "execute_pipeline",
    "description": "Run up to 8 dependent read steps. Use read_files.from_hits for slices around search hits. Never runs commands or writes.",
    "inputSchema": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "cwd",
        "steps"
      ],
      "properties": {
        "cwd": {"type": "string"},
        "steps": {
          "type": "array",
          "minItems": 1,
          "maxItems": 8,
          "items": {
            "type": "object",
            "additionalProperties": false,
            "required": [
              "id",
              "tool"
            ],
            "properties": {
              "id": {
                "type": "string",
                "pattern": "^[A-Za-z][A-Za-z0-9_-]{0,23}$"
              },
              "tool": {
                "type": "string",
                "enum": [
                  "read_files",
                  "inspect_files",
                  "search_files",
                  "graph_lookup"
                ]
              },
              "args": {
                "type": "object",
                "description": "Native read arguments without cwd. No substitutions."
              },
              "depends_on": {
                "type": "array",
                "maxItems": 7,
                "uniqueItems": true,
                "items": {
                  "type": "string",
                  "pattern": "^[A-Za-z][A-Za-z0-9_-]{0,23}$"
                }
              },
              "from_hits": {
                "type": "string",
                "pattern": "^[A-Za-z][A-Za-z0-9_-]{0,23}$",
                "description": "For read_files only. ID of search_files or inspect_files with patterns. Replaces args.files."
              },
              "radius": {
                "type": "integer",
                "minimum": 0,
                "maximum": 20,
                "default": 2
              },
              "max_hits": {
                "type": "integer",
                "minimum": 1,
                "maximum": 5,
                "default": 3
              }
            }
          }
        },
        "on_error": {
          "type": "string",
          "enum": [
            "stop",
            "skip"
          ],
          "default": "stop",
          "description": "skip continues independent branches only."
        },
        "max_chars": {
          "type": "integer",
          "minimum": 1600,
          "maximum": 24000,
          "default": 12000
        }
      }
    }
  },
  {
    "name": "parallel_batch",
    "description": "Run 1-8 independent protected queries, two at a time. Each item supplies tool and its normal args without cwd. Ordered, zero-based duplicate_of. Prefer inspect_files for related lookups. max_chars defaults to 12000.",
    "inputSchema": {
      "type": "object",
      "properties": {
        "cwd": {
          "type": "string",
          "minLength": 1,
          "maxLength": 512
        },
        "items": {
          "type": "array",
          "items": {
            "type": "object",
            "properties": {
              "tool": {
                "type": "string",
                "enum": [
                  "read_files",
                  "inspect_files",
                  "search_files",
                  "graph_lookup"
                ]
              },
              "args": {
                "type": "object",
                "properties": {
                  "files": {
                    "type": "array",
                    "items": {
                      "type": "object",
                      "properties": {
                        "path": {
                          "type": "string",
                          "minLength": 1,
                          "maxLength": 512
                        },
                        "start": {
                          "type": "integer",
                          "minimum": 1,
                          "maximum": 2147483647
                        },
                        "end": {
                          "type": "integer",
                          "minimum": 1,
                          "maximum": 2147483647
                        }
                      },
                      "required": [
                        "path"
                      ],
                      "additionalProperties": false
                    },
                    "minItems": 1,
                    "maxItems": 32
                  },
                  "focus_reason": {
                    "type": "string",
                    "minLength": 3,
                    "maxLength": 1024
                  },
                  "patterns": {
                    "type": "array",
                    "items": {
                      "type": "string",
                      "minLength": 1,
                      "maxLength": 1024
                    },
                    "minItems": 1,
                    "maxItems": 16
                  },
                  "context": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 10
                  },
                  "base": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 512
                  },
                  "globs": {
                    "type": "array",
                    "items": {
                      "type": "string",
                      "minLength": 1,
                      "maxLength": 512
                    },
                    "minItems": 1,
                    "maxItems": 32
                  },
                  "regex": {
                    "type": "boolean"
                  },
                  "case_sensitive": {
                    "type": "boolean"
                  },
                  "max_hits": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 300
                  },
                  "dirs": {
                    "type": "array",
                    "items": {
                      "type": "string",
                      "minLength": 1,
                      "maxLength": 512
                    },
                    "minItems": 1,
                    "maxItems": 16
                  },
                  "paths": {
                    "type": "array",
                    "items": {
                      "type": "string",
                      "minLength": 1,
                      "maxLength": 512
                    },
                    "minItems": 1,
                    "maxItems": 32
                  },
                  "max_entries": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 300
                  },
                  "query": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 120
                  },
                  "scope": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 512
                  },
                  "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 20
                  }
                },
                "required": [],
                "additionalProperties": false
              }
            },
            "required": [
              "tool",
              "args"
            ],
            "additionalProperties": false
          },
          "minItems": 1,
          "maxItems": 8
        },
        "max_chars": {
          "type": "integer",
          "minimum": 2048,
          "maximum": 32000
        }
      },
      "required": [
        "cwd",
        "items"
      ],
      "additionalProperties": false
    }
  },
  {
    "name": "edit_and_check",
    "description": "Commit existing protected snapshot once, then run one scoped check. Resume pending job by ID. Never resubmit edits to retry a check.",
    "inputSchema": {
      "type": "object",
      "properties": {
        "cwd": {
          "type": "string",
          "minLength": 3
        },
        "version": {
          "type": "string",
          "minLength": 1,
          "description": "Version from read_files, inspect_files or edit_snapshot on this connection."
        },
        "edits": {
          "type": "array",
          "minItems": 1,
          "maxItems": 48,
          "items": {
            "type": "object",
            "additionalProperties": false,
            "required": [
              "path",
              "old",
              "new"
            ],
            "properties": {
              "path": {"type": "string"},
              "old": {"type": "string"},
              "new": {"type": "string"}
            }
          }
        },
        "command": {
          "type": "string",
          "minLength": 1,
          "description": "One targeted command, e.g. python -m unittest tests.test_x.TestX.test_y, python -m pytest tests/test_x.py, node --test tests/a.test.js or cargo test module::case. No shell chains."
        },
        "shell": {
          "type": "string",
          "enum": [
            "auto",
            "powershell",
            "bash"
          ]
        },
        "timeout_s": {
          "type": "integer",
          "minimum": 1,
          "maximum": 3600,
          "default": 90
        },
        "wait_ms": {
          "type": "integer",
          "minimum": 0,
          "maximum": 20000,
          "default": 4000
        },
        "focus_reason": {
          "type": "string",
          "minLength": 3
        }
      },
      "additionalProperties": false,
      "required": [
        "cwd",
        "version",
        "edits",
        "command"
      ]
    }
  },
  {
    "name": "collect_jobs",
    "description": "Wait once for multiple jobs started on this connection. At most two concurrent status calls, one total deadline. Never cancels jobs.",
    "inputSchema": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "job_ids"
      ],
      "properties": {
        "job_ids": {
          "type": "array",
          "minItems": 1,
          "maxItems": 32,
          "uniqueItems": true,
          "items": {
            "type": "string",
            "pattern": "^[A-Za-z0-9_.:-]{1,128}$"
          }
        },
        "wait_ms": {
          "type": "integer",
          "minimum": 100,
          "maximum": 20000,
          "default": 10000
        },
        "max_parallel": {
          "type": "integer",
          "minimum": 1,
          "maximum": 2,
          "default": 2
        },
        "max_chars": {
          "type": "integer",
          "minimum": 1024,
          "maximum": 32768,
          "default": 12000,
          "description": "Total Python character limit for stdout, stderr and error excerpts across jobs."
        }
      }
    }
  },
  {
    "name": "session_stats",
    "description": "Show connection-local MCP call counts, failures, duplicates, times and estimated requests avoided. Does not measure model turns or latency.",
    "inputSchema": {
      "type": "object",
      "properties": {},
      "additionalProperties": false
    }
  },
  {
    "name": "task_state",
    "description": "Optional shared handoff for multi-step work. Use one project cwd + task_id. get or define requirements (revision=0 to create). Mutations require current revision. record id/status/evidence; share evidence; bind relative paths to detect changes. assign id/owner is advisory. Short non-sensitive facts only, no source, prompts, logs or commands. Expires after 7 days. Acceptance is reported evidence only.",
    "inputSchema": {
      "type": "object",
      "required": [
        "cwd",
        "task_id",
        "action"
      ],
      "properties": {
        "cwd": {"type": "string"},
        "task_id": {"type": "string"},
        "action": {
          "type": "string",
          "enum": [
            "get",
            "define",
            "record",
            "invalidate",
            "share",
            "assign"
          ]
        },
        "revision": {
          "type": "integer",
          "minimum": 0
        },
        "stage": {"type": "string"},
        "requirements": {
          "type": "array",
          "items": {
            "type": "object",
            "properties": {
              "id": {"type": "string"},
              "title": {"type": "string"},
              "verify": {"type": "string"},
              "depends_on":{"type":"array","maxItems":16,"items":{"type":"string"}},
              "resources":{"type":"array","maxItems":16,"items":{"type":"string"}},
              "inputs":{"type":"array","maxItems":16,"items":{"type":"string"}},
              "artifact":{"type":"string"},
              "expect":{"type":"string"}
            },
            "required": [
              "id",
              "title"
            ],
            "additionalProperties": false
          },
          "maxItems": 32
        },
        "id": {"type": "string"},
        "status": {
          "type": "string",
          "enum": [
            "unverified",
            "implemented",
            "passed",
            "failed",
            "blocked"
          ]
        },
        "owner": {"type": "string"},
        "ids": {
          "type": "array",
          "items": {"type": "string"},
          "maxItems": 16
        },
        "paths": {
          "type": "array",
          "items": {"type": "string"},
          "maxItems": 16
        },
        "evidence": {"type": "string"}
      },
      "additionalProperties": false
    }
  },
  {
    "name": "change_impact",
    "description": "Estimate static impact and propose scoped tests. Supply paths relative to game/ for indexed projects. Else supply project paths and available tests. Never runs tests.",
    "inputSchema": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "cwd"
      ],
      "properties": {
        "cwd": {"type": "string"},
        "paths": {
          "type": "array",
          "items": {"type": "string"},
          "maxItems": 32
        },
        "symbols": {
          "type": "array",
          "items": {"type": "string"},
          "maxItems": 16
        },
        "available": {
          "type": "array",
          "items": {"type": "string"},
          "maxItems": 512
        },
        "required": {
          "type": "boolean",
          "description": "Full check explicitly required by project/user"
        },
        "depth": {
          "type": "integer",
          "minimum": 1,
          "maximum": 3
        }
      }
    }
  }
]"##;
