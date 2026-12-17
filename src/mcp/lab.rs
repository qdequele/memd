//! MCP protocol in Lab mode: the memory tools, backed by the Lab Memory API.
//!
//! Same tool names and argument shapes as local mode for save_memory,
//! get_memory, read_memory, update_memory, forget_memory, list_memories and
//! stats, plus an optional `visibility`. The entity/relation tools and
//! history are not listed: the Lab does not have them. Arguments that only
//! the local engine understands (`entities`, `relations`, `entity`, …) are
//! accepted and ignored, so agents prompted for local mode keep working.
//! Every `scope` argument is mapped to a portable scope first.
//!
//! The connection acts in one Lab project; `initialize` names it in the
//! instructions (from `GET /memory`, else the one remembered at sign-in).

use super::protocol::{
    PROTOCOL_VERSION, SERVER_NAME, err, ok, str_array, str_field, tool_error, tool_text,
};
use crate::lab::client::{LabClient, ListQuery, MemoryPatch, NewMemory, SearchRequest};
use crate::lab::credentials::LabProject;
use crate::lab::scope::portable_scope;
use crate::memory::MemoryType;
use serde_json::{Value, json};

pub async fn handle_message(client: &LabClient, msg: Value) -> Option<Value> {
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id = msg.get("id").cloned()?;
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => Some(ok(id, initialize_result(client.project().await.as_ref()))),
        "ping" => Some(ok(id, json!({}))),
        "tools/list" => Some(ok(id, json!({ "tools": tool_defs() }))),
        "tools/call" => Some(handle_tool_call(client, id, params).await),
        other => Some(err(id, -32601, &format!("method not found: {other}"))),
    }
}

/// Where the memories live, for the instructions' first sentence.
fn where_line(project: Option<&LabProject>) -> String {
    let project = match project {
        Some(p) => format!("the Meilisearch Lab project {}", p.label()),
        None => "your Meilisearch Lab project".to_string(),
    };
    format!(
        "memd is your persistent long-term memory, stored in the Memory of {project} \
and shared with every LLM tool you use. Memories are SHARED WITH THE TEAM \
MEMBERS WHO USE THIS PROJECT unless saved with `visibility: \"personal\"`. \
This memd works in this one project for every repository; the user switches \
project with `memd login`.\n\n"
    )
}

const SERVER_INSTRUCTIONS: &str =
    "- RECALL FIRST: before starting a task or answering from assumed context, call \
`get_memory` with the user's goal and `scope` set to the project root path. \
Recall includes the project's parent scopes and `global`.
- SAVE WHAT OUTLIVES THE SESSION: decisions (with the why), conventions, \
stable facts about a project, reusable solutions. One fact per memory, \
self-contained. Set `type` (decision, preference, fact, task) and `scope` \
(project root path, or `global` for user-wide truths). Use \
`visibility: \"personal\"` for anything only the user should see; preferences \
and `global` memories are personal by default.
- NEVER SAVE SECRETS: no API keys, tokens, passwords, credentials, personal \
data or customer data — teammates can read team memories.
- DO NOT SAVE what is already on disk (code, README, instruction files) or \
what only matters to the current conversation. Search before saving and \
`update_memory` a near-duplicate instead of adding another.
- Results are lightweight rows with a snippet; call `read_memory(id)` for the \
full text, `list_memories` to browse, `stats` for an overview.";

fn initialize_result(project: Option<&LabProject>) -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION") },
        "instructions": format!("{}{SERVER_INSTRUCTIONS}", where_line(project))
    })
}

const TYPES: &str = "fact, preference, decision, task, project_overview, agent_instruction, file_annotation, code_note, reference.";

pub(crate) fn tool_defs() -> Value {
    let visibility = json!({ "type": "string", "enum": ["personal", "team"], "description": "'team' (every team member who uses this Lab project can read it) or 'personal' (only you). Omitted: personal for preferences and global memories, team otherwise. Memories in a project without a git remote are always personal." });
    let visibility_filter = json!({ "type": "string", "enum": ["personal", "team"], "description": "Only personal or only team memories." });
    json!([
        {
            "name": "save_memory",
            "description": "Persist a memory in the Lab project's Memory so any LLM tool (yours or a teammate's, for team memories) can recall it later. Identical content is not saved twice. Never save secrets.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "content": { "type": "string", "description": "The memory text." },
                    "type": { "type": "string", "description": TYPES },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "scope": { "type": "string", "description": "'global' (user-wide) or the absolute path of the project root the memory belongs to; memd maps it to the repository (e.g. github.com/org/repo)." },
                    "title": { "type": "string" },
                    "visibility": visibility
                },
                "required": ["content"]
            }
        },
        {
            "name": "get_memory",
            "description": "Recall memories by hybrid (keyword + semantic) search. Returns lightweight rows (metadata, `visibility`, `mine`, and a query-aware snippet). Call read_memory(id) for the full text.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "description": "Max rows (default 10, max 100)." },
                    "offset": { "type": "integer", "description": "Paging offset." },
                    "type": { "type": "string" },
                    "scope": { "type": "string", "description": "Project root path. Matches memories in this project, its parent scopes, and 'global'." },
                    "since": { "type": "integer", "description": "Unix seconds lower bound." },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "visibility": visibility_filter,
                    "mine": { "type": "boolean", "description": "Only memories you saved." },
                    "semantic_ratio": { "type": "number", "description": "0.0 keyword .. 1.0 vector." },
                    "crop_length": { "type": "integer", "description": "Words to crop the snippet to." }
                },
                "required": ["query"]
            }
        },
        {
            "name": "read_memory",
            "description": "Fetch one memory by id, with its complete content.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }
        },
        {
            "name": "update_memory",
            "description": "Update fields of an existing memory by id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "content": { "type": "string" },
                    "title": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "scope": { "type": "string" },
                    "type": { "type": "string" },
                    "visibility": visibility
                },
                "required": ["id"]
            }
        },
        {
            "name": "forget_memory",
            "description": "Delete a memory by id.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }
        },
        {
            "name": "list_memories",
            "description": "List memories (last changed first), optionally filtered by type/scope/visibility. Metadata-only rows by default; opt into content with include_content.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "type": { "type": "string" },
                    "scope": { "type": "string" },
                    "visibility": visibility_filter,
                    "source": { "type": "string", "description": "mcp, api, cli, hook, crawler or console." },
                    "mine": { "type": "boolean", "description": "Only memories you saved." },
                    "limit": { "type": "integer", "description": "Max rows (default 20, max 100)." },
                    "offset": { "type": "integer", "description": "Paging offset." },
                    "include_content": { "type": "boolean", "description": "Include full content (default false)." }
                }
            }
        },
        {
            "name": "stats",
            "description": "Memory statistics: total count and counts by type, scope, source and visibility.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

async fn handle_tool_call(client: &LabClient, id: Value, params: Value) -> Value {
    let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    let result = match name {
        "save_memory" => save_memory(client, &args).await,
        "get_memory" => get_memory(client, &args).await,
        "read_memory" => read_memory(client, &args).await,
        "update_memory" => update_memory(client, &args).await,
        "forget_memory" => forget_memory(client, &args).await,
        "list_memories" => list_memories(client, &args).await,
        "stats" => client
            .stats()
            .await
            .and_then(|s| Ok(serde_json::to_value(s)?)),
        "save_entity" | "explore" | "forget_relation" | "history" => Err(anyhow::anyhow!(
            "`{name}` is not available in Meilisearch Lab mode"
        )),
        other => Err(anyhow::anyhow!("unknown tool: {other}")),
    };
    match result {
        Ok(v) => ok(id, tool_text(&v)),
        Err(e) => ok(id, tool_error(&format!("{e:#}"))),
    }
}

/// A `type` argument, validated (entities are not Lab memories).
pub(crate) fn type_arg(args: &Value) -> anyhow::Result<Option<String>> {
    match str_field(args, "type") {
        None => Ok(None),
        Some(t) => match MemoryType::parse(&t) {
            Some(MemoryType::Entity) | None => anyhow::bail!("unknown memory type `{t}` ({TYPES})"),
            Some(ty) => Ok(Some(ty.as_str().to_string())),
        },
    }
}

/// A `visibility` argument, validated.
pub(crate) fn visibility_arg(args: &Value) -> anyhow::Result<Option<String>> {
    match str_field(args, "visibility") {
        None => Ok(None),
        Some(v) if v == "personal" || v == "team" => Ok(Some(v)),
        Some(v) => anyhow::bail!("`visibility` must be \"personal\" or \"team\", not `{v}`"),
    }
}

fn u64_arg(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(|v| v.as_u64())
}

fn id_arg(args: &Value) -> anyhow::Result<String> {
    str_field(args, "id").ok_or_else(|| anyhow::anyhow!("`id` is required"))
}

fn tags_arg(args: &Value) -> Option<Vec<String>> {
    args.get("tags").map(|_| str_array(args, "tags"))
}

/// The body `save_memory` posts for these arguments.
pub(crate) fn save_body(args: &Value) -> anyhow::Result<NewMemory> {
    let content = str_field(args, "content")
        .filter(|c| !c.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("`content` is required"))?;
    let scope = portable_scope(str_field(args, "scope").as_deref());
    Ok(NewMemory {
        content,
        title: str_field(args, "title"),
        r#type: type_arg(args)?,
        tags: tags_arg(args),
        visibility: scope.visibility(visibility_arg(args)?),
        scope: Some(scope.scope),
        key: None,
        source: Some("mcp".to_string()),
        source_client: str_field(args, "source_client"),
        source_path: None,
    })
}

async fn save_memory(client: &LabClient, args: &Value) -> anyhow::Result<Value> {
    let saved = client.save(&save_body(args)?).await?;
    Ok(json!({ "id": saved.id, "visibility": saved.visibility, "created": saved.created }))
}

async fn get_memory(client: &LabClient, args: &Value) -> anyhow::Result<Value> {
    let scope = str_field(args, "scope").map(|s| portable_scope(Some(&s)).scope);
    let req = SearchRequest {
        q: str_field(args, "query").unwrap_or_default(),
        r#type: type_arg(args)?,
        scope,
        visibility: visibility_arg(args)?,
        source: str_field(args, "source"),
        tags: args.get("tags").map(|_| str_array(args, "tags")),
        since: args.get("since").and_then(|v| v.as_i64()),
        mine: args.get("mine").and_then(|v| v.as_bool()),
        limit: u64_arg(args, "limit").map(|n| n.min(100)),
        offset: u64_arg(args, "offset"),
        crop_length: u64_arg(args, "crop_length"),
        semantic_ratio: args.get("semantic_ratio").and_then(|v| v.as_f64()),
    };
    let r = client.search(&req).await?;
    Ok(json!({
        "count": r.memories.len(),
        "estimatedTotalHits": r.total,
        "semantic": r.semantic,
        "memories": r.memories,
    }))
}

async fn read_memory(client: &LabClient, args: &Value) -> anyhow::Result<Value> {
    let id = id_arg(args)?;
    match client.get(&id).await? {
        Some(row) => Ok(json!({ "memory": row })),
        None => Ok(json!({ "memory": Value::Null, "error": format!("no memory with id {id}") })),
    }
}

async fn update_memory(client: &LabClient, args: &Value) -> anyhow::Result<Value> {
    let id = id_arg(args)?;
    let mut visibility = visibility_arg(args)?;
    let scope = str_field(args, "scope").map(|s| {
        let p = portable_scope(Some(&s));
        visibility = p.visibility(visibility.take());
        p.scope
    });
    let patch = MemoryPatch {
        content: str_field(args, "content"),
        title: str_field(args, "title"),
        r#type: type_arg(args)?,
        tags: tags_arg(args),
        scope,
        visibility,
    };
    match client.update(&id, &patch).await? {
        Some(row) => Ok(json!({ "updated": true, "id": id, "memory": row })),
        None => Ok(json!({ "updated": false, "id": id })),
    }
}

async fn forget_memory(client: &LabClient, args: &Value) -> anyhow::Result<Value> {
    let id = id_arg(args)?;
    let deleted = client.delete(&id).await?;
    Ok(json!({ "deleted": deleted, "id": id }))
}

async fn list_memories(client: &LabClient, args: &Value) -> anyhow::Result<Value> {
    let q = ListQuery {
        r#type: type_arg(args)?,
        scope: str_field(args, "scope").map(|s| portable_scope(Some(&s)).scope),
        visibility: visibility_arg(args)?,
        source: str_field(args, "source"),
        mine: args.get("mine").and_then(|v| v.as_bool()),
        limit: Some(u64_arg(args, "limit").unwrap_or(20).min(100)),
        offset: u64_arg(args, "offset"),
        include_content: args.get("include_content").and_then(|v| v.as_bool()),
    };
    let r = client.list(&q).await?;
    Ok(json!({
        "count": r.memories.len(),
        "estimatedTotalHits": r.total,
        "memories": r.memories,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lab::client::tests::{spawn_mock, token_client};

    fn names() -> Vec<String> {
        tool_defs()
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn lists_the_memory_tools_without_entities_or_history() {
        let mut n = names();
        n.sort();
        assert_eq!(
            n,
            [
                "forget_memory",
                "get_memory",
                "list_memories",
                "read_memory",
                "save_memory",
                "stats",
                "update_memory"
            ]
        );
        let defs = tool_defs();
        for tool in [
            "save_memory",
            "update_memory",
            "get_memory",
            "list_memories",
        ] {
            let t = defs
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == tool)
                .unwrap();
            assert!(
                t["inputSchema"]["properties"]["visibility"].is_object(),
                "{tool}"
            );
        }
    }

    #[test]
    fn instructions_say_shared_with_the_team_and_no_secrets() {
        let i = initialize_result(None);
        let text = i["instructions"].as_str().unwrap();
        assert!(text.contains("SHARED WITH") && text.contains("personal"));
        assert!(text.contains("NEVER SAVE SECRETS"));
        assert!(text.contains("your Meilisearch Lab project"), "{text}");
        assert!(text.starts_with("memd is your persistent long-term memory"));
    }

    #[tokio::test]
    async fn initialize_names_the_connected_project() {
        let (base, _) = spawn_mock("sxat_t").await;
        let client = token_client(&base, "sxat_t");
        let msg = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {}});
        let resp = handle_message(&client, msg).await.unwrap();
        let text = resp["result"]["instructions"].as_str().unwrap();
        assert!(
            text.contains("the Meilisearch Lab project Backend (abcdefghijkl)"),
            "{text}"
        );
        assert!(text.contains("TEAM MEMBERS WHO USE THIS PROJECT"), "{text}");
        assert!(text.contains("`memd login`"), "{text}");
    }

    #[test]
    fn save_body_validates_and_forces_personal_for_local_paths() {
        assert!(save_body(&json!({})).is_err());
        assert!(save_body(&json!({"content": "x", "type": "entity"})).is_err());
        assert!(save_body(&json!({"content": "x", "visibility": "public"})).is_err());
        let dir = tempfile::tempdir().unwrap();
        let b = save_body(&json!({
            "content": "x", "scope": dir.path().to_string_lossy(), "visibility": "team"
        }))
        .unwrap();
        assert_eq!(b.visibility.as_deref(), Some("personal"));
        let b = save_body(&json!({"content": "x"})).unwrap();
        assert_eq!(b.scope.as_deref(), Some("global"));
        assert_eq!(b.visibility, None);
    }

    #[tokio::test]
    async fn save_memory_posts_the_expected_body() {
        let (base, mock) = spawn_mock("sxat_t").await;
        let client = token_client(&base, "sxat_t");
        let msg = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "save_memory", "arguments": {
                "content": "We deploy on Fridays.", "type": "decision", "tags": ["ops"],
                "scope": "github.com/Org/Repo", "title": "Deploys", "visibility": "team",
                "entities": ["ignored"]
            }}
        });
        let resp = handle_message(&client, msg).await.unwrap();
        assert_eq!(resp["result"]["isError"], false, "{resp}");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("\"id\": \"m1\""), "{text}");
        let reqs = mock.requests.lock().unwrap();
        assert_eq!(
            reqs[0].1,
            json!({
                "content": "We deploy on Fridays.", "title": "Deploys", "type": "decision",
                "tags": ["ops"], "scope": "github.com/org/repo", "visibility": "team",
                "source": "mcp"
            })
        );
    }

    #[tokio::test]
    async fn entity_tools_are_refused_and_rows_show_visibility_and_mine() {
        let (base, _) = spawn_mock("sxat_t").await;
        let client = token_client(&base, "sxat_t");
        let call = |name: &str, args: Value| json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": name, "arguments": args}});
        let r = handle_message(&client, call("explore", json!({"name": "x"})))
            .await
            .unwrap();
        assert_eq!(r["result"]["isError"], true);
        let r = handle_message(&client, call("get_memory", json!({"query": "x"})))
            .await
            .unwrap();
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        let v: Value = serde_json::from_str(text).unwrap();
        assert_eq!(v["memories"][0]["visibility"], "personal");
        assert_eq!(v["memories"][0]["mine"], true);
        assert_eq!(v["estimatedTotalHits"], 3);
        let r = handle_message(&client, call("read_memory", json!({"id": "nope"})))
            .await
            .unwrap();
        assert!(
            r["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("no memory")
        );
    }
}
