use nanocode_sync::Atom;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const MAX_TASKS: usize = 256;
const MAX_TODOS: usize = 256;
const MAX_INPUT: usize = 64 * 1024;
const MAX_OUTPUT: usize = 64 * 1024;
const MAX_TEXT: usize = 8 * 1024;
const MAX_METADATA: usize = 16 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Task {
    id: String,
    subject: String,
    description: String,
    active_form: Option<String>,
    status: String,
    owner: Option<String>,
    metadata: Map<String, Value>,
    blocks: BTreeSet<String>,
    blocked_by: BTreeSet<String>,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    next_id: u64,
    tasks: BTreeMap<String, Task>,
    todos: Vec<Value>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    version: u32,
    state: State,
}

#[derive(Clone, Default, Debug)]
pub struct ClaudeTasks {
    state: Arc<Atom<State>>,
}

impl ClaudeTasks {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> Result<Value, String> {
        Ok(json!({"version": 1, "state": &*self.state.get()}))
    }

    pub fn restore(&self, checkpoint: Value) -> Result<(), String> {
        let cp: Checkpoint = serde_json::from_value(checkpoint)
            .map_err(|e| format!("invalid task checkpoint: {e}"))?;
        if cp.version != 1 {
            return Err("unsupported task checkpoint version".into());
        }
        validate_state(&cp.state)?;
        self.state.set(cp.state);
        Ok(())
    }

    #[must_use]
    pub fn definitions() -> Vec<Value> {
        let mut defs: Vec<Value> = ["TaskCreate", "TaskGet", "TaskList", "TaskUpdate"]
            .into_iter()
            .map(crate::upstream::tool_value)
            .collect();
        defs.push(json!({"name":"TodoWrite","description":"Replace the session-local todo list.","input_schema":{"type":"object","properties":{"todos":{"type":"array","maxItems":MAX_TODOS,"items":{"type":"object","properties":{"content":{"type":"string"},"status":{"type":"string","enum":["pending","in_progress","completed"]},"activeForm":{"type":"string"}},"required":["content","status","activeForm"],"additionalProperties":false}}},"required":["todos"],"additionalProperties":false}}));
        defs
    }

    #[must_use]
    pub fn tool_schemas() -> Vec<Value> {
        Self::definitions()
    }

    pub async fn execute(&self, name: &str, input: Value) -> Result<String, String> {
        check_bytes(&input, MAX_INPUT, "task input exceeds 64 KiB")?;
        let fields = input.as_object().ok_or("task input must be an object")?;
        let allowed: &[&str] = match name {
            "TaskCreate" => &["subject", "description", "activeForm", "metadata"],
            "TaskGet" => &["taskId"],
            "TaskList" => &[],
            "TaskUpdate" => &[
                "taskId",
                "subject",
                "description",
                "activeForm",
                "status",
                "addBlocks",
                "addBlockedBy",
                "owner",
                "metadata",
            ],
            "TodoWrite" => &["todos"],
            _ => return Err(format!("unknown task tool: {name}")),
        };
        if let Some(f) = fields.keys().find(|k| !allowed.contains(&k.as_str())) {
            return Err(format!("unsupported {name} field: {f}"));
        }
        let result = match name {
            "TaskCreate" => self.create(fields)?,
            "TaskGet" => {
                let id = req_text(fields, "taskId")?;
                self.state.read(|s| task_result(s.tasks.get(id)))
            }
            "TaskList" => self.state.read(|s| list_result(&s.tasks)),
            "TaskUpdate" => self.update(fields)?,
            "TodoWrite" => self.todo_write(fields)?,
            _ => unreachable!(),
        };
        let out = serde_json::to_string(&result).map_err(|e| e.to_string())?;
        if out.len() > MAX_OUTPUT {
            return Err("task output exceeds 64 KiB".into());
        }
        Ok(out)
    }

    fn create(&self, fields: &Map<String, Value>) -> Result<Value, String> {
        let subject = req_text(fields, "subject")?.to_owned();
        let description = req_text(fields, "description")?.to_owned();
        let active_form = opt_text(fields, "activeForm")?.map(str::to_owned);
        let metadata = parse_meta(fields)?.unwrap_or_default();
        self.state.modify(|state| {
            if state.tasks.len() >= MAX_TASKS {
                return Err("session task limit reached".into());
            }
            let next_id = state
                .next_id
                .checked_add(1)
                .ok_or("task ID limit reached")?;
            let id = next_id.to_string();
            let result = json!({"task": {"id": id, "subject": subject}});
            ensure_output(&result)?;
            state.tasks.insert(
                id.clone(),
                Task {
                    id,
                    subject: subject.clone(),
                    description: description.clone(),
                    active_form: active_form.clone(),
                    status: "pending".into(),
                    owner: None,
                    metadata: metadata.clone(),
                    blocks: BTreeSet::new(),
                    blocked_by: BTreeSet::new(),
                },
            );
            ensure_readable(&state.tasks)?;
            state.next_id = next_id;
            Ok(result)
        })
    }

    fn update(&self, fields: &Map<String, Value>) -> Result<Value, String> {
        let id = req_text(fields, "taskId")?.to_owned();
        let (subject, description, active_form, owner, status) = (
            opt_text(fields, "subject")?,
            opt_text(fields, "description")?,
            opt_text(fields, "activeForm")?,
            opt_text(fields, "owner")?,
            opt_text(fields, "status")?,
        );
        if status.is_some_and(|v| !matches!(v, "pending" | "in_progress" | "completed" | "deleted"))
        {
            return Err("invalid status".into());
        }
        let (blocks, blocked_by, changes) = (
            id_list(fields, "addBlocks")?,
            id_list(fields, "addBlockedBy")?,
            parse_meta(fields)?,
        );
        self.state.modify(|state| {
            let original = state.tasks.get(&id).ok_or("task not found")?;
            let old_status = original.status.clone();
            if status == Some("deleted") {
                if fields.keys().any(|k| k != "taskId" && k != "status") {
                    return Err("deleted status cannot be combined with other changes".into());
                }
                let res = json!({"success": true, "taskId": id, "updatedFields": ["status"], "statusChange": {"from": old_status, "to": "deleted"}});
                ensure_output(&res)?;
                state.tasks.remove(&id);
                for task in state.tasks.values_mut() {
                    task.blocks.remove(&id);
                    task.blocked_by.remove(&id);
                }
                return Ok(res);
            }
            let mut cand = original.clone();
            let mut updated = Vec::new();
            for (key, val) in [
                ("subject", subject),
                ("description", description),
                ("activeForm", active_form),
                ("owner", owner),
                ("status", status),
            ] {
                if let Some(v) = val {
                    match key {
                        "subject" => cand.subject = v.to_owned(),
                        "description" => cand.description = v.to_owned(),
                        "activeForm" => cand.active_form = Some(v.to_owned()),
                        "owner" => cand.owner = Some(v.to_owned()),
                        "status" => cand.status = v.to_owned(),
                        _ => unreachable!(),
                    }
                    updated.push(key);
                }
            }
            if let Some(changes) = &changes {
                for (k, v) in changes {
                    if v.is_null() {
                        cand.metadata.remove(k);
                    } else {
                        cand.metadata.insert(k.clone(), v.clone());
                    }
                }
                check_bytes(&cand.metadata, MAX_METADATA, "task metadata exceeds 16 KiB")?;
                updated.push("metadata");
            }
            updated.extend(["addBlocks", "addBlockedBy"].into_iter().filter(|k| fields.contains_key(*k)));
            let edges: Vec<(String, String)> = blocks
                .iter()
                .map(|t| (id.clone(), t.clone()))
                .chain(blocked_by.iter().map(|s| (s.clone(), id.clone())))
                .collect();
            for (s, t) in &edges {
                if s == t {
                    return Err("task cannot depend on itself".into());
                }
                if !state.tasks.contains_key(s) || !state.tasks.contains_key(t) {
                    return Err("dependency task not found".into());
                }
            }
            if has_cycle(&state.tasks, &edges) {
                return Err("dependency cycle".into());
            }
            let mut res = json!({"success": true, "taskId": id, "updatedFields": updated});
            if let Some(s) = status
                && s != old_status
            {
                res["statusChange"] = json!({"from": old_status, "to": s});
            }
            ensure_output(&res)?;
            state.tasks.insert(id.clone(), cand);
            for (s, t) in edges {
                state.tasks.get_mut(&s).expect("validated").blocks.insert(t.clone());
                state.tasks.get_mut(&t).expect("validated").blocked_by.insert(s);
            }
            ensure_readable(&state.tasks)?;
            Ok(res)
        })
    }

    fn todo_write(&self, fields: &Map<String, Value>) -> Result<Value, String> {
        let todos = fields
            .get("todos")
            .and_then(Value::as_array)
            .ok_or("missing or invalid todos")?;
        validate_todos(todos)?;
        self.state.modify(|state| {
            let res = json!({"oldTodos": state.todos, "newTodos": todos});
            ensure_output(&res)?;
            state.todos.clone_from(todos);
            Ok(res)
        })
    }
}

fn check_bytes(value: &impl Serialize, max: usize, err: &str) -> Result<(), String> {
    let v = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    (v.len() <= max).then_some(()).ok_or_else(|| err.into())
}

fn ensure_output(value: &Value) -> Result<(), String> {
    check_bytes(value, MAX_OUTPUT, "task output exceeds 64 KiB")
}

fn validate_state(state: &State) -> Result<(), String> {
    if state.tasks.len() > MAX_TASKS {
        return Err("session task limit reached".into());
    }
    for (id, task) in &state.tasks {
        let n = id
            .parse::<u64>()
            .map_err(|_| "invalid checkpoint task ID")?;
        if n == 0 || n > state.next_id || n.to_string() != *id || task.id != *id {
            return Err("invalid checkpoint task ID watermark or identity".into());
        }
        if [&task.subject, &task.description]
            .into_iter()
            .chain(&task.active_form)
            .chain(&task.owner)
            .any(|t| t.len() > MAX_TEXT)
        {
            return Err("checkpoint task text exceeds 8 KiB".into());
        }
        if !matches!(
            task.status.as_str(),
            "pending" | "in_progress" | "completed"
        ) {
            return Err("invalid checkpoint task status".into());
        }
        check_bytes(&task.metadata, MAX_METADATA, "metadata exceeds 16 KiB")?;
        let bad = task.blocks.iter().any(|t| {
            t == id
                || !state
                    .tasks
                    .get(t)
                    .is_some_and(|o| o.blocked_by.contains(id))
        }) || task
            .blocked_by
            .iter()
            .any(|s| s == id || !state.tasks.get(s).is_some_and(|o| o.blocks.contains(id)));
        if bad {
            return Err("invalid checkpoint dependency".into());
        }
    }
    if has_cycle(&state.tasks, &[]) {
        return Err("checkpoint dependency cycle".into());
    }
    validate_todos(&state.todos)?;
    ensure_output(&json!({"oldTodos": state.todos, "newTodos": []}))?;
    ensure_readable(&state.tasks)
}

fn validate_todos(todos: &[Value]) -> Result<(), String> {
    if todos.len() > MAX_TODOS {
        return Err("session todo limit reached".into());
    }
    for todo in todos {
        let obj = todo.as_object().ok_or("todo must be an object")?;
        if obj.len() != 3
            || obj
                .keys()
                .any(|k| !matches!(k.as_str(), "content" | "status" | "activeForm"))
        {
            return Err("todo must contain only content, status, activeForm".into());
        }
        req_text(obj, "content")?;
        req_text(obj, "activeForm")?;
        if !matches!(
            req_text(obj, "status")?,
            "pending" | "in_progress" | "completed"
        ) {
            return Err("invalid todo status".into());
        }
    }
    Ok(())
}

fn task_result(task: Option<&Task>) -> Value {
    json!({"task": task.map(|t| json!({"id": t.id, "subject": t.subject, "description": t.description, "status": t.status, "blocks": t.blocks, "blockedBy": t.blocked_by}))})
}

fn list_result(tasks: &BTreeMap<String, Task>) -> Value {
    let list: Vec<Value> = tasks
        .values()
        .map(|t| {
            let mut item = json!({"id": t.id, "subject": t.subject, "status": t.status, "blockedBy": t.blocked_by});
            t.owner.as_ref().map(|owner| item["owner"] = json!(owner));
            item
        })
        .collect();
    json!({"tasks": list})
}

fn ensure_readable(tasks: &BTreeMap<String, Task>) -> Result<(), String> {
    ensure_output(&list_result(tasks))?;
    tasks
        .values()
        .try_for_each(|t| ensure_output(&task_result(Some(t))))
}

fn req_text<'a>(fields: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    let val = fields
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing or invalid {key}"))?;
    (val.len() <= MAX_TEXT)
        .then_some(val)
        .ok_or_else(|| format!("{key} exceeds 8 KiB"))
}

fn opt_text<'a>(fields: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, String> {
    fields
        .contains_key(key)
        .then(|| req_text(fields, key))
        .transpose()
}

fn parse_meta(fields: &Map<String, Value>) -> Result<Option<Map<String, Value>>, String> {
    let Some(val) = fields.get("metadata") else {
        return Ok(None);
    };
    let obj = val.as_object().ok_or("metadata must be an object")?;
    check_bytes(obj, MAX_METADATA, "metadata exceeds 16 KiB")?;
    Ok(Some(obj.clone()))
}

fn id_list(fields: &Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    let Some(val) = fields.get(key) else {
        return Ok(Vec::new());
    };
    let list = val
        .as_array()
        .ok_or_else(|| format!("{key} must be an array"))?;
    if list.len() > MAX_TASKS {
        return Err(format!("{key} exceeds task limit"));
    }
    list.iter()
        .map(|e| {
            e.as_str()
                .filter(|s| !s.is_empty() && s.len() <= MAX_TEXT)
                .map(str::to_owned)
                .ok_or_else(|| format!("{key} must contain task IDs"))
        })
        .collect()
}

fn has_cycle(tasks: &BTreeMap<String, Task>, extra: &[(String, String)]) -> bool {
    fn visit<'a>(
        id: &'a str,
        tasks: &'a BTreeMap<String, Task>,
        extra: &'a [(String, String)],
        marks: &mut BTreeMap<&'a str, u8>,
    ) -> bool {
        match marks.get(id) {
            Some(1) => return true,
            Some(2) => return false,
            _ => {}
        }
        marks.insert(id, 1);
        let chain = tasks
            .get(id)
            .into_iter()
            .flat_map(|t| t.blocks.iter().map(String::as_str))
            .chain(
                extra
                    .iter()
                    .filter(|(s, _)| s == id)
                    .map(|(_, t)| t.as_str()),
            );
        for target in chain {
            if visit(target, tasks, extra, marks) {
                return true;
            }
        }
        marks.insert(id, 2);
        false
    }
    let mut marks = BTreeMap::new();
    tasks.keys().any(|id| visit(id, tasks, extra, &mut marks))
}
