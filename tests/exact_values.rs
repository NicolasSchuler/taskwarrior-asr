//! Changes to existing tasks and filters keep text, tags and project names exactly as given, also
//! where Taskwarrior's command line would read them as something else: `\t` as a tab, `+1on1` as a
//! new title, `project:end-to-end` as a calculation.
mod support;
use serde_json::{Value, json};
use support::*;
use taskvoice::testing::{
    CommitOptions, DirectChange, PatchField, TaskPatch, TaskUpdate, TaskwarriorClient, UndoBatch,
};

const TASK: &str = "11111111-1111-4111-8111-111111111111";

/// Text that Taskwarrior rewrites when it is given after `--`.
const ODD_TEXTS: &[&str] = &[
    r"Fix C:\temp\new path",
    r"Use \textbf and \newline in the abstract",
    r"pattern is \u001b[ then digits",
    r"ends with a backslash \",
    r#""quoted from start to end""#,
    "'single quotes'",
    r#""first" and "last""#,
    "\"",
    "Explain U+00E9 to the reviewers",
];

/// Tags the command line does not read as tags (`a-b` only on Taskwarrior 2.x).
const ODD_TAGS: &[&str] = &[
    "1on1",
    "2fa",
    "2026",
    "1e5",
    "3d",
    "2026-01-01",
    "follow-up",
    "été",
    "status",
];

/// Projects the command line would compute from the task's own fields or settings.
const ODD_PROJECTS: &[&str] = &[
    "end-to-end",
    "start-up",
    "status",
    "status.page",
    "due",
    "tags",
    "project",
    "id",
    "due.year",
    "1.due",
    "client",
    "client-x",
    "system.version",
    "Büro",
    "2026-q1",
];

fn isolated() -> (IsolatedEnv, TaskwarriorClient) {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let tw = TaskwarriorClient::with_isolated_store("task", &env.taskrc, &env.taskdata);
    (env, tw)
}

/// Settings and attributes a change must neither lose nor fill in.
fn configure(env: &IsolatedEnv) {
    use std::io::Write;
    let mut rc = std::fs::OpenOptions::new()
        .append(true)
        .open(&env.taskrc)
        .unwrap();
    writeln!(
        rc,
        "uda.client.type=string\nuda.estimate.type=numeric\nuda.size.type=string\n\
         uda.size.default=big\nuda.issue-ref.type=string\nuda.issue-ref.default=none\nuda.priority.default=M\ndefault.project=inbox\ndefault.due=eom"
    )
    .unwrap();
}

fn seed(env: &IsolatedEnv) -> Value {
    let other = "22222222-2222-4222-8222-222222222222";
    env.import_tasks(&[json!({"uuid": other, "description": "Other", "status": "pending"})]);
    env.import_tasks(&[json!({
        "uuid": TASK, "description": "Original title", "status": "pending",
        "entry": "20260101T000000Z", "modified": "20260102T000000Z",
        "start": "20260103T000000Z", "project": "paper", "client": "ACME", "estimate": 2.5,
        "orphan": "kept", "tags": ["keep"], "depends": [other],
        "annotations": [
            {"entry": "20260101T000001Z", "description": r"see C:\temp"},
            {"entry": "20260101T000002Z", "description": "second"},
        ],
    })]);
    task(env)
}

fn task(env: &IsolatedEnv) -> Value {
    env.export()
        .into_iter()
        .find(|task| task["uuid"] == TASK)
        .expect("the task still exists")
}

/// `task` without what every change updates.
fn stable(task: &Value) -> Value {
    let mut task = task.clone();
    for changing in ["modified", "urgency", "id"] {
        task.as_object_mut().unwrap().remove(changing);
    }
    // Taskwarrior lists tags in no particular order.
    if let Some(tags) = task.get_mut("tags").and_then(Value::as_array_mut) {
        tags.sort_by_key(|tag| tag.as_str().unwrap().to_owned());
    }
    task
}

fn change(env: &IsolatedEnv, tw: &TaskwarriorClient, update: TaskUpdate) -> UndoBatch {
    let change = DirectChange::Update(update);
    tw.apply_recorded_change(
        TASK,
        &change,
        &CommitOptions::default(),
        &env.state_dir,
        "test",
    )
    .unwrap_or_else(|err| panic!("{change:?}: {err}"))
}

fn patch(patch: TaskPatch) -> TaskUpdate {
    TaskUpdate { patch, note: None }
}

/// Make the change, check that only `expect` (field and new value, `null` for removed) differs
/// afterwards, undo it, and check that the task is as before.
fn change_and_undo(
    env: &IsolatedEnv,
    tw: &TaskwarriorClient,
    update: TaskUpdate,
    expect: &[(&str, Value)],
) {
    let label = format!("{update:?}");
    let before = stable(&task(env));
    let mut wanted = before.clone();
    for (field, value) in expect {
        let wanted = wanted.as_object_mut().unwrap();
        if value.is_null() {
            wanted.remove(*field);
        } else {
            wanted.insert((*field).to_owned(), value.clone());
        }
    }
    let batch = change(env, tw, update);
    assert_eq!(stable(&task(env)), stable(&wanted), "{label}");
    assert_eq!(batch.items[0].warning, None, "{label}");
    let report = tw.undo_last_batch(&env.state_dir).unwrap().unwrap();
    assert_eq!(stable(&task(env)), before, "undo of {label}");
    assert_eq!(report.warnings, Vec::<String>::new(), "undo of {label}");
}

#[test]
fn an_update_and_its_undo_keep_text_exactly() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    configure(&env);
    seed(&env);
    for text in ODD_TEXTS {
        let title = patch(TaskPatch {
            description: Some((*text).into()),
            ..TaskPatch::default()
        });
        change_and_undo(&env, &tw, title, &[("description", json!(text))]);
    }
    // The other way round: undo has to put the odd title back.
    for text in ODD_TEXTS {
        env.import_tasks(&[json!({
            "uuid": TASK, "description": text, "status": "pending", "project": "paper",
            "due": "20270101T000000Z", "priority": "L", "size": "small",
            "entry": "20260101T000000Z",
        })]);
        let title = patch(TaskPatch {
            description: Some("Plain title".into()),
            ..TaskPatch::default()
        });
        change_and_undo(&env, &tw, title, &[("description", json!("Plain title"))]);
    }
}

#[test]
fn a_note_and_its_undo_keep_text_exactly() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    configure(&env);
    let before = stable(&seed(&env));
    let notes = |task: &Value| -> Vec<String> {
        task["annotations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|note| note["description"].as_str().unwrap().to_owned())
            .collect()
    };
    for text in ODD_TEXTS {
        // On its own, and after a field change.
        for with_priority in [false, true] {
            let batch = change(
                &env,
                &tw,
                TaskUpdate {
                    patch: TaskPatch {
                        priority: if with_priority {
                            PatchField::Set(taskvoice::testing::Priority::H)
                        } else {
                            PatchField::Unchanged
                        },
                        ..TaskPatch::default()
                    },
                    note: Some((*text).into()),
                },
            );
            assert_eq!(batch.items[0].warning, None, "{text}");
            let mut found = notes(&task(&env));
            found.sort();
            let mut wanted = vec![r"see C:\temp".to_owned(), "second".into(), (*text).into()];
            wanted.sort();
            assert_eq!(found, wanted, "{text}");
            tw.undo_last_batch(&env.state_dir).unwrap().unwrap();
            assert_eq!(stable(&task(&env)), before, "undo of the note {text}");
        }
    }
}

#[test]
fn tags_are_added_and_removed_whatever_they_look_like() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    configure(&env);
    seed(&env);
    for tag in ODD_TAGS {
        let add = patch(TaskPatch {
            add_tags: vec![(*tag).into(), "plain".into()],
            ..TaskPatch::default()
        });
        change_and_undo(
            &env,
            &tw,
            add.clone(),
            &[("tags", json!(["keep", tag, "plain"]))],
        );
        change(&env, &tw, add);
        let remove = patch(TaskPatch {
            remove_tags: vec![(*tag).into()],
            ..TaskPatch::default()
        });
        change_and_undo(&env, &tw, remove, &[("tags", json!(["keep", "plain"]))]);
        tw.undo_last_batch(&env.state_dir).unwrap().unwrap();
    }
}

#[test]
fn a_task_moves_to_any_project_and_back() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    configure(&env);
    seed(&env);
    let set = |project: &str| {
        patch(TaskPatch {
            project: PatchField::Set(project.into()),
            ..TaskPatch::default()
        })
    };
    for project in ODD_PROJECTS {
        change_and_undo(&env, &tw, set(project), &[("project", json!(project))]);
    }
    // Names taskvoice itself never writes come back too.
    for project in [
        "My project (old)",
        "it's \"mine\"",
        r"C:\temp",
        "end-to-end",
    ] {
        env.import_tasks(&[json!({
            "uuid": TASK, "description": "Original title", "status": "pending",
            "project": project, "due": "20270101T000000Z", "priority": "L", "size": "small",
            "entry": "20260101T000000Z",
        })]);
        change_and_undo(&env, &tw, set("paper"), &[("project", json!("paper"))]);
    }
}

#[test]
fn a_change_written_by_import_fills_in_no_default() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    configure(&env);
    // Without project, due date, priority and `size`, which all have a default here.
    let bare = env._tmp.path().join("bare.json");
    let row = json!([{"uuid": TASK, "description": "Bare", "status": "pending"}]);
    std::fs::write(&bare, row.to_string()).unwrap();
    env.task(&[
        "rc.default.project=",
        "rc.default.due=",
        "rc.uda.size.default=",
        "rc.uda.priority.default=",
        "import",
        bare.to_str().unwrap(),
    ]);
    let before = stable(&task(&env));
    for field in ["project", "due", "priority", "size"] {
        assert!(before.get(field).is_none(), "{field}: {before}");
    }
    // Clearing and an odd title in one change.
    let odd = TaskPatch {
        description: Some(r"Fix C:\temp".into()),
        add_tags: vec!["1on1".into()],
        wait: PatchField::Set("2027-06-01T09:00:00".into()),
        project: PatchField::Clear,
        due: PatchField::Clear,
        priority: PatchField::Clear,
        ..TaskPatch::default()
    };
    change(&env, &tw, patch(odd));
    let after = task(&env);
    for field in ["project", "due", "priority", "size"] {
        assert!(after.get(field).is_none(), "{field}: {after}");
    }
    assert_eq!(after["description"], r"Fix C:\temp");
    assert_eq!(after["tags"], json!(["1on1"]));
    assert!(after["wait"].is_string(), "{after}");
    tw.undo_last_batch(&env.state_dir).unwrap().unwrap();
    assert_eq!(stable(&task(&env)), before);
}

#[test]
fn lists_and_searches_find_every_project_and_tag() {
    if !task_installed() {
        return;
    }
    let (env, _) = isolated();
    configure(&env);
    let names: Vec<&str> = ODD_PROJECTS
        .iter()
        .chain(["paper"].iter())
        .copied()
        .collect();
    let mut rows = Vec::new();
    for (i, project) in names.iter().enumerate() {
        rows.push(json!({
            "uuid": format!("33333333-3333-4333-8333-{i:012}"), "status": "pending",
            "description": format!("Task {i} of {project}"), "project": project,
            "client": "ACME", "due": "20270101T000000Z",
        }));
        rows.push(json!({
            "uuid": format!("44444444-4444-4444-8444-{i:012}"), "status": "pending",
            "description": format!("Subtask {i} of {project}"), "project": format!("{project}.sub"),
        }));
    }
    for (i, tag) in ODD_TAGS.iter().enumerate() {
        rows.push(json!({
            "uuid": format!("55555555-5555-4555-8555-{i:012}"), "status": "completed",
            "description": format!("Finding {i}"), "project": "lab", "tags": [tag],
            "entry": "20261201T000000Z", "end": "20261201T000000Z",
        }));
        // Contains the tag's name, but is another tag.
        rows.push(json!({
            "uuid": format!("66666666-6666-4666-8666-{i:012}"), "status": "completed",
            "description": "Decoy", "project": "lab", "tags": [format!("{tag}x")],
            "entry": "20261201T000000Z", "end": "20261201T000000Z",
        }));
    }
    env.import_tasks(&rows);
    // An agent's `list_todos` goes through the same filters as every list on the command line.
    let mut calls = Vec::new();
    let mut expected = Vec::new();
    for project in &names {
        calls.push(("list_todos", json!({"project": project})));
        // The project and its subprojects, some of which are in the list themselves.
        let mut within: Vec<String> = rows
            .iter()
            .filter(|row| {
                let name = row["project"].as_str().unwrap();
                name == *project || name.starts_with(&format!("{project}."))
            })
            .map(|row| row["description"].as_str().unwrap().to_owned())
            .collect();
        within.sort();
        expected.push(within);
    }
    for (i, tag) in ODD_TAGS.iter().enumerate() {
        calls.push((
            "list_todos",
            json!({"project": "lab", "status": "completed", "tag": tag}),
        ));
        expected.push(vec![format!("Finding {i}")]);
    }
    let mut command = env.cmd();
    command.arg("mcp");
    let results = mcp_calls(command, "2025-11-25", &calls);
    for ((call, expected), (payload, is_error)) in calls.iter().zip(expected).zip(&results) {
        assert!(!is_error, "{call:?}: {payload}");
        let mut found: Vec<&str> = payload["todos"]
            .as_array()
            .unwrap_or_else(|| panic!("{call:?}: {payload}"))
            .iter()
            .map(|task| task["description"].as_str().unwrap())
            .collect();
        found.sort_unstable();
        assert_eq!(found, expected, "{call:?}");
    }
}

#[test]
fn an_agents_update_and_undo_on_the_command_line_keep_odd_values() {
    if !task_installed() {
        return;
    }
    let (env, _) = isolated();
    configure(&env);
    seed(&env);
    let mut command = env.cmd();
    command.arg("mcp");
    let title = r"Use \textbf and \newline";
    let results = mcp_calls(
        command,
        "2025-11-25",
        &[
            (
                "update_todo",
                json!({
                    "id_or_uuid": TASK, "any_project": true, "description": title,
                    "add_tags": ["1on1", "follow-up"], "remove_tags": ["keep"],
                    "project": "end-to-end", "annotate": r"see \tau in eq 3",
                }),
            ),
            (
                "update_todo",
                json!({
                    "id_or_uuid": TASK, "any_project": true, "remove_tags": ["1on1"],
                    "priority": "H",
                }),
            ),
        ],
    );
    assert!(results.iter().all(|(_, error)| !error), "{results:?}");
    assert!(
        results
            .iter()
            .all(|(item, _)| item["item"]["warning"].is_null()),
        "{results:?}"
    );
    let changed = stable(&task(&env));
    assert_eq!(changed["description"], title);
    assert_eq!(changed["tags"], json!(["follow-up"]));
    assert_eq!(changed["project"], "end-to-end");
    assert_eq!(changed["priority"], "H");
    assert_eq!(
        changed["annotations"][2]["description"],
        r"see \tau in eq 3"
    );
    for _ in 0..2 {
        let out = env.cmd().args(["undo", "--yes"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    let restored = task(&env);
    assert_eq!(restored["description"], "Original title");
    assert_eq!(restored["tags"], json!(["keep"]));
    assert_eq!(restored["project"], "paper");
    assert_eq!(restored["annotations"].as_array().unwrap().len(), 2);
}

/// A hook that rewrites the task it is given with `sed`.
#[cfg(unix)]
fn rewriting_hook(lines_read: usize, sed: &str) -> String {
    format!("#!/bin/sh\nsed -n '{lines_read}p' | sed '{sed}'\n")
}

#[cfg(unix)]
#[test]
fn a_value_a_hook_changes_is_reported_after_the_change_and_after_undo() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let project = |name: &str| {
        patch(TaskPatch {
            project: PatchField::Set(name.into()),
            ..TaskPatch::default()
        })
    };
    seed(&env);
    env.install_hook(
        "on-modify.rename",
        &rewriting_hook(2, r#"s/"project":"lab"/"project":"lab.team"/"#),
    );
    let batch = change(&env, &tw, project("lab"));
    let warning = batch.items[0].warning.as_deref().unwrap_or_default();
    assert!(
        warning.contains("now shows another project than requested"),
        "{warning}"
    );
    // The recorded change is what was stored, so undo still works.
    assert!(batch.undo_available(), "{batch:?}");
    let report = tw.undo_last_batch(&env.state_dir).unwrap().unwrap();
    assert_eq!(report.warnings, Vec::<String>::new());
    assert_eq!(task(&env)["project"], "paper");

    // Now the hook changes what undo puts back, and Taskwarrior still reports success.
    change(&env, &tw, project("other"));
    env.install_hook(
        "on-modify.rename",
        &rewriting_hook(2, r#"s/"project":"paper"/"project":"paper.old"/"#),
    );
    let report = tw.undo_last_batch(&env.state_dir).unwrap().unwrap();
    assert_eq!(report.warnings.len(), 1, "{report:?}");
    assert!(
        report.warnings[0].contains("now shows another project than before the change"),
        "{report:?}"
    );
}

#[cfg(unix)]
#[test]
fn the_receipt_of_a_new_task_shows_what_was_stored() {
    if !task_installed() {
        return;
    }
    let (env, _) = isolated();
    env.install_hook(
        "on-add.rename",
        &rewriting_hook(
            1,
            r#"s/"description":"Call Ana"/"description":"Call Ana (lab)","due":"20270301T120000Z"/; s/"gpu",*//"#,
        ),
    );
    let out = env
        .cmd()
        .args(["add", "--json", "-t", "gpu", "Call Ana"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    let item = receipt.pointer("/items/0").unwrap_or(&receipt);
    assert_eq!(item["description"], "Call Ana (lab)", "{receipt}");
    assert!(item["due"].is_string(), "{receipt}");
    let warning = item["warning"].as_str().unwrap_or_default();
    assert!(
        warning.contains("another description and tags than requested"),
        "{receipt}"
    );
}

#[test]
fn undo_of_a_completed_waiting_task_gives_no_warning() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    seed(&env);
    env.task(&[TASK, "modify", "wait:20270601T000000Z"]);
    let before = stable(&task(&env));
    for direct in [DirectChange::Complete, DirectChange::Delete] {
        tw.apply_recorded_change(
            TASK,
            &direct,
            &CommitOptions::default(),
            &env.state_dir,
            "test",
        )
        .unwrap();
        let report = tw.undo_last_batch(&env.state_dir).unwrap().unwrap();
        assert_eq!(report.warnings, Vec::<String>::new(), "{direct:?}");
        assert_eq!(stable(&task(&env)), before, "{direct:?}");
    }
}
