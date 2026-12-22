//! Recorded mutations and undo in disposable Taskwarrior stores.
mod support;
use std::fs;
use support::*;
use taskvoice::TaskwarriorError;
use taskvoice::testing::TaskwarriorClient;
use taskvoice::testing::{
    CommitOptions, DirectChange, ItemKind, PatchField, Priority, StructuredItem, TaskPatch,
    TaskUpdate, UndoOutcome, history_path, peek_last_undo_batch,
};

fn isolated() -> (IsolatedEnv, TaskwarriorClient) {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let tw = TaskwarriorClient::with_isolated_store("task", &env.taskrc, &env.taskdata);
    (env, tw)
}

fn todo(text: &str) -> StructuredItem {
    StructuredItem {
        kind: ItemKind::Todo,
        target: None,
        description: text.into(),
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: vec![],
    }
}

fn update(target: &str, priority: Priority) -> StructuredItem {
    StructuredItem {
        kind: ItemKind::Update,
        target: Some(target.into()),
        priority: Some(priority),
        ..todo("")
    }
}

fn seed(env: &IsolatedEnv) -> String {
    env.task(&["add", "priority:L", "--", "Seed"]);
    env.export()[0]["uuid"].as_str().unwrap().to_owned()
}

#[cfg(unix)]
fn substitute(env: &IsolatedEnv, script: &str) -> TaskwarriorClient {
    use std::os::unix::fs::PermissionsExt;
    let path = env._tmp.path().join("wrapped-task");
    fs::write(&path, format!("#!/bin/sh\n{script}\nexec task \"$@\"\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    TaskwarriorClient::with_isolated_store(path, &env.taskrc, &env.taskdata)
}

#[test]
fn uuid_preflight_reads_once_then_rechecks_before_later_writes() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let first = seed(&env);
    env.task(&["add", "priority:L", "--", "Another"]);
    let tasks = env.export();
    let second = tasks.iter().find(|t| t["uuid"] != first).unwrap()["uuid"]
        .as_str()
        .unwrap();
    let opts = CommitOptions::default();
    let state = &env.state_dir;
    let plan = [update(&first, Priority::H), update(second, Priority::M)];
    let batch = tw.commit_batch(&plan, &opts, state).unwrap();
    // One preflight, two modifications, two post-reads, one fresh prior.
    assert_eq!(tw.call_count(), 6);
    assert!(batch.undo_available());
    tw.undo_last_batch(state).unwrap().unwrap();
    assert!(env.export().iter().all(|t| t["priority"] == "L"));
    let missing = update("00000000-0000-4000-8000-000000000001", Priority::M);
    assert!(
        tw.commit_batch(&[plan[0].clone(), missing], &opts, state)
            .is_err()
    );
    let first_id = tasks.iter().find(|t| t["uuid"] == first).unwrap()["id"].to_string();
    let repeated = [
        StructuredItem::complete(first_id, None),
        plan[1].clone(),
        plan[0].clone(),
    ];
    assert!(tw.commit_batch(&repeated, &opts, state).is_err());
    env.task(&[&first, "modify", "project:paper"]);
    assert!(
        tw.commit_batch_scoped(&plan, &opts, state, None, Some("paper"))
            .is_err()
    );
    env.task(&[second, "done"]);
    assert!(tw.commit_batch(&plan, &opts, state).is_err());
    assert!(env.export().iter().all(|t| t["priority"] == "L"));
    assert!(peek_last_undo_batch(state).unwrap().is_none());
}

#[test]
#[cfg(unix)]
fn an_external_edit_after_preflight_stops_the_remaining_writes() {
    if !task_installed() {
        return;
    }
    let (env, _) = isolated();
    let first = seed(&env);
    env.task(&["add", "priority:L", "--", "Second"]);
    let tasks = env.export();
    let second = tasks.iter().find(|t| t["uuid"] != first).unwrap()["uuid"]
        .as_str()
        .unwrap();
    // Use this test's explicit store even if the caller has a different TASKDATA.
    let tw = substitute(
        &env,
        &format!(
            r#"
        for arg in "$@"; do
            if [ "$arg" = modify ]; then
                task "$@" || exit 1
                task "$1" "$2" rc.confirmation=no {second} done >/dev/null || exit 1
                exit 0
            fi
        done"#
        ),
    );
    let err = tw
        .commit_batch(
            &[update(&first, Priority::H), update(second, Priority::M)],
            &CommitOptions::default(),
            &env.state_dir,
        )
        .unwrap_err();
    let TaskwarriorError::PartialBatch {
        committed_batch,
        remaining,
        ..
    } = err
    else {
        panic!("{err}")
    };
    assert_eq!(committed_batch.items.len(), 1);
    assert_eq!(remaining.len(), 1);
    let after = tw.fetch_task(second).unwrap().unwrap();
    assert_eq!(after.status, "completed");
    assert_eq!(after.priority.as_deref(), Some("L"));
    assert_eq!(
        peek_last_undo_batch(&env.state_dir)
            .unwrap()
            .unwrap()
            .batch
            .items
            .len(),
        1
    );
}

#[test]
#[cfg(unix)]
fn uncertain_annotations_and_failed_post_reads_keep_acknowledged_writes() {
    if !task_installed() {
        return;
    }
    let (env, _) = isolated();
    let uuid = seed(&env);
    let state = &env.state_dir;
    let opts = CommitOptions::default();
    let interrupted = substitute(
        &env,
        r#"for arg in "$@"; do
        if [ "$arg" = annotate ]; then task "$@" || exit 1; kill -TERM $$; fi
    done"#,
    );
    let patch = TaskUpdate {
        patch: TaskPatch {
            priority: PatchField::Set(Priority::H),
            ..TaskPatch::default()
        },
        note: Some("Only once".into()),
    };
    let batch = interrupted
        .apply_recorded_change(&uuid, &DirectChange::Update(patch), &opts, state, "test")
        .unwrap();
    assert!(
        batch.items[0]
            .warning
            .as_deref()
            .unwrap()
            .contains("Check whether")
    );
    let journal = peek_last_undo_batch(state).unwrap().unwrap().batch;
    assert_eq!(
        journal.items[0].undo.as_ref().unwrap().follow_up_notes,
        [taskvoice::testing::AnnotationOutcome::Unknown]
    );
    let rows = env.export();
    assert_eq!(rows[0]["priority"], "H");
    assert_eq!(rows[0]["annotations"].as_array().unwrap().len(), 1);
    let unreadable = substitute(
        &env,
        r#"for arg in "$@"; do
        if [ "$arg" = export ]; then echo broken; exit 0; fi
    done"#,
    );
    let failed = unreadable.commit_batch(
        &[update(&uuid, Priority::M), update(&uuid, Priority::L)],
        &opts,
        state,
    );
    assert!(failed.is_err());
    assert_eq!(unreadable.call_count(), 1);
    let created = unreadable
        .commit_batch(&[todo("Recorded once")], &opts, state)
        .unwrap();
    assert!(!created.undo_available());
    assert!(
        created.items[0]
            .warning
            .as_deref()
            .unwrap()
            .contains("Could not verify")
    );
    assert_eq!(
        peek_last_undo_batch(state).unwrap().unwrap().batch.batch_id,
        created.batch_id
    );
    assert_eq!(env.export().len(), 2);
}

#[test]
fn preview_reports_conflicts_and_repeated_changes_keep_reverse_order() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let uuid = seed(&env);
    let state = &env.state_dir;
    let items = [
        update(&uuid, Priority::M),
        update(&uuid, Priority::H),
        todo("Independent"),
    ];
    let batch = tw
        .commit_batch(&items, &CommitOptions::default(), state)
        .unwrap();
    let receipt = batch.receipt_json().unwrap();
    assert_eq!(receipt["undo_available"], true);
    assert!(receipt["items"][2].get("undo").is_none());
    assert!(batch.items[0].receipt_json().unwrap().get("undo").is_none());
    assert!(
        serde_json::to_value(&batch).unwrap()["items"][2]
            .get("undo")
            .is_some()
    );
    let created = batch.items[2].uuid.as_ref().unwrap();
    let preview = tw.preview_undo(state).unwrap().unwrap();
    assert!(
        preview.receipt_json().unwrap()["items"][0]
            .get("undo")
            .is_none()
    );
    assert_eq!(preview.reversals, vec![UndoOutcome::Ready; 3]);
    env.task(&[&uuid, "modify", "priority:", "+later"]);
    let file = history_path(state);
    let before = fs::read(&file).unwrap();
    let preview = tw.preview_undo(state).unwrap().unwrap();
    assert_eq!(fs::read(&file).unwrap(), before);
    assert!(matches!(
        preview.reversals.as_slice(),
        [
            UndoOutcome::Conflict { .. },
            UndoOutcome::Conflict { .. },
            UndoOutcome::Ready
        ]
    ));
    assert!(matches!(
        tw.undo_last_batch(state),
        Err(TaskwarriorError::UndoIncomplete { .. })
    ));
    let pending = peek_last_undo_batch(state).unwrap().unwrap();
    assert_eq!(pending.batch.items, batch.items[..2]);
    assert_eq!(tw.fetch_task(created).unwrap().unwrap().status, "deleted");
    assert_eq!(tw.fetch_task(&uuid).unwrap().unwrap().priority, None);
    env.task(&[&uuid, "modify", "priority:H"]);
    tw.undo_last_batch(state).unwrap().unwrap();
    let restored = tw.fetch_task(&uuid).unwrap().unwrap();
    assert_eq!(restored.priority.as_deref(), Some("L"));
    assert_eq!(restored.tags, ["later"]);
    assert!(tw.undo_last_batch(state).unwrap().is_none());
}

#[test]
fn undo_does_not_delete_changed_creations_or_replace_legacy_state() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let state = &env.state_dir;
    let batch = tw
        .commit_batch(
            &[todo("First"), todo("Second")],
            &CommitOptions::default(),
            state,
        )
        .unwrap();
    // Two writes and one batched export, including snapshots.
    assert_eq!(tw.call_count(), 3);
    tw.reset_call_count();
    let uuid = batch.items[0].uuid.as_ref().unwrap();
    env.task(&[uuid, "annotate", "--", "More work"]);
    assert!(matches!(
        tw.preview_undo(state).unwrap().unwrap().reversals[0],
        UndoOutcome::Conflict { .. }
    ));
    assert_eq!(
        tw.call_count(),
        1,
        "preview should read both tasks together"
    );
    assert!(tw.undo_last_batch(state).is_err());
    let mut legacy = peek_last_undo_batch(state).unwrap().unwrap().batch;
    legacy.items[0].undo = None;
    fs::write(history_path(state), serde_json::to_string(&legacy).unwrap()).unwrap();
    let report = tw.undo_last_batch(state).unwrap().unwrap();
    assert!(matches!(report.reversals[0], UndoOutcome::Skipped { .. }));
    assert_eq!(tw.fetch_task(uuid).unwrap().unwrap().status, "pending");
}

#[cfg(unix)]
#[test]
fn optional_and_primary_annotation_failures_have_different_results() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let state = &env.state_dir;
    let uuid = seed(&env);
    let refusing = substitute(
        &env,
        r#"for arg in "$@"; do
        if [ "$arg" = annotate ]; then echo rejected >&2; exit 1; fi
    done"#,
    );
    let mut patch = TaskUpdate {
        note: Some("Note".into()),
        ..TaskUpdate::default()
    };
    let apply = |patch| {
        refusing.apply_recorded_change(
            &uuid,
            &DirectChange::Update(patch),
            &CommitOptions::default(),
            state,
            "test",
        )
    };
    assert!(apply(patch.clone()).is_err());
    assert!(peek_last_undo_batch(state).unwrap().is_none());
    patch.patch.priority = PatchField::Set(Priority::H);
    let batch = apply(patch).unwrap();
    assert!(batch.undo_available());
    assert!(batch.items[0].warning.is_some());
    assert_eq!(batch.items[0].annotation, None);
    assert_eq!(
        batch.items[0].undo.as_ref().unwrap().follow_up_notes,
        [taskvoice::testing::AnnotationOutcome::Rejected]
    );
    tw.undo_last_batch(state).unwrap().unwrap();
    assert_eq!(
        tw.fetch_task(&uuid).unwrap().unwrap().priority.as_deref(),
        Some("L")
    );
}

#[cfg(unix)]
#[test]
fn undo_keeps_a_failed_note_removal_without_repeating_status_restoration() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let state = &env.state_dir;
    let uuid = seed(&env);
    tw.commit_batch(
        &[StructuredItem::complete(&uuid, Some("Check report"))],
        &CommitOptions::default(),
        state,
    )
    .unwrap();
    let refusing = substitute(
        &env,
        r#"for arg in "$@"; do
        if [ "$arg" = denotate ]; then echo rejected >&2; exit 1; fi
    done"#,
    );
    assert!(matches!(
        refusing.undo_last_batch(state),
        Err(TaskwarriorError::UndoIncomplete { .. })
    ));
    let restored = tw.fetch_task(&uuid).unwrap().unwrap();
    assert_eq!(restored.status, "pending");
    assert_eq!(restored.annotations.len(), 1);
    // A native completion after the partial reversal must survive retry.
    env.task(&[&uuid, "done"]);
    tw.undo_last_batch(state).unwrap().unwrap();
    let restored = tw.fetch_task(&uuid).unwrap().unwrap();
    assert_eq!(restored.status, "completed");
    assert!(restored.annotations.is_empty());
}

#[cfg(unix)]
#[test]
fn missing_uuid_and_failed_journal_never_advertise_undo() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let state = &env.state_dir;
    let silent = substitute(&env, r#"exec task "$@" >/dev/null 2>&1"#);
    let batch = silent
        .commit_batch(&[todo("No receipt")], &CommitOptions::default(), state)
        .unwrap();
    assert!(!batch.undo_available());
    assert!(batch.items[0].warning.is_some());
    assert!(matches!(
        tw.undo_last_batch(state).unwrap().unwrap().reversals[0],
        UndoOutcome::Skipped { .. }
    ));
    let unwritable = state.join("unwritable");
    fs::create_dir_all(history_path(&unwritable)).unwrap();
    let batch = tw
        .commit_batch(
            &[todo("No journal"), todo("Same batch")],
            &CommitOptions::default(),
            &unwritable,
        )
        .unwrap();
    assert!(!batch.undo_available());
    assert!(!batch.items[1].undo_available());
    assert!(
        batch.items[0]
            .warning
            .as_deref()
            .unwrap()
            .contains("undo history")
    );
    assert_eq!(env.export().len(), 3);
}

#[cfg(unix)]
#[test]
fn timeout_after_native_write_separates_uncertain_item_from_unattempted_suffix() {
    if !task_installed() {
        return;
    }
    let (env, _) = isolated();
    let mut timeout = substitute(
        &env,
        r#"input=''
for arg in "$@"; do [ "$arg" = import ] && input=$(cat); done
case "$input" in *'"Uncertain"'*) printf '%s' "$input" | task "$@"; exec sleep 15 ;; esac
if [ -n "$input" ]; then printf '%s' "$input" | task "$@"; exit $?; fi"#,
    );
    timeout.timeout = std::time::Duration::from_secs(2);
    let state = &env.state_dir;
    let items = [todo("Known"), todo("Uncertain"), todo("Unattempted")];
    let err = timeout
        .commit_batch(&items, &CommitOptions::default(), state)
        .unwrap_err();
    let TaskwarriorError::MutationUnknown {
        committed_batch,
        uncertain,
        remaining,
        ..
    } = err
    else {
        panic!("{err}")
    };
    assert_eq!(committed_batch.unwrap().items.len(), 1);
    assert_eq!(*uncertain, items[1]);
    assert_eq!(remaining, items[2..]);
    assert_eq!(
        peek_last_undo_batch(state)
            .unwrap()
            .unwrap()
            .batch
            .items
            .len(),
        1
    );
    assert_eq!(env.export().len(), 2);
}

#[test]
fn target_status_and_project_are_rechecked_before_any_writes() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let uuid = seed(&env);
    let state = &env.state_dir;
    let opts = CommitOptions::default();
    let items = [todo("Must not land"), StructuredItem::complete("1", None)];
    assert!(
        tw.commit_batch_scoped(&items, &opts, state, Some("test"), Some("other"))
            .is_err()
    );
    assert!(
        tw.apply_recorded_change_scoped(
            &uuid,
            &DirectChange::Delete,
            &opts,
            state,
            "test",
            Some("other")
        )
        .is_err()
    );
    env.task(&[&uuid, "done"]);
    assert!(
        tw.commit_batch(
            &[
                todo("Also must not land"),
                StructuredItem::complete(uuid, None)
            ],
            &opts,
            state
        )
        .is_err()
    );
    assert_eq!(env.export().len(), 1);
    assert!(peek_last_undo_batch(state).unwrap().is_none());
}

#[test]
fn unchanged_fields_and_native_reversals_are_not_rewritten() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let uuid = seed(&env);
    let state = &env.state_dir;
    let batch = tw
        .commit_batch(
            &[update(&uuid, Priority::L)],
            &CommitOptions::default(),
            state,
        )
        .unwrap();
    assert!(!batch.undo_available(), "no field was changed");
    env.task(&[&uuid, "modify", "priority:H"]);
    let report = tw.undo_last_batch(state).unwrap().unwrap();
    assert_eq!(report.reversals, [UndoOutcome::AlreadyReverted]);
    assert_eq!(
        tw.fetch_task(&uuid).unwrap().unwrap().priority.as_deref(),
        Some("H")
    );
    tw.commit_batch(
        &[update(&uuid, Priority::M)],
        &CommitOptions::default(),
        state,
    )
    .unwrap();
    env.task(&[&uuid, "modify", "priority:H"]);
    let report = tw.undo_last_batch(state).unwrap().unwrap();
    assert_eq!(report.reversals, [UndoOutcome::AlreadyReverted]);
}

#[test]
fn extra_native_attributes_prevent_deletion() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let state = &env.state_dir;
    let batch = tw
        .commit_batch(&[todo("Follow up")], &CommitOptions::default(), state)
        .unwrap();
    let uuid = batch.items[0].uuid.as_ref().unwrap();
    env.task(&[uuid, "modify", "until:2099-12-01"]);
    let preview = tw.preview_undo(state).unwrap().unwrap();
    assert!(matches!(preview.reversals[0], UndoOutcome::Conflict { .. }));
    assert!(tw.undo_last_batch(state).is_err());
    assert_eq!(tw.fetch_task(uuid).unwrap().unwrap().status, "pending");
}

#[cfg(unix)]
#[test]
fn competing_writers_serialize_the_prior_read_and_journal_append() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let uuid = seed(&env);
    let state = &env.state_dir;
    let ready = env._tmp.path().join("first-read");
    let release = env._tmp.path().join("continue");
    let delayed = substitute(
        &env,
        r#"
dir=$(dirname "$0")
if [ ! -e "$dir/first-read" ]; then
    touch "$dir/first-read"
    n=0
    while [ ! -f "$dir/continue" ] && [ "$n" -lt 6000 ]; do
        sleep 0.01
        n=$((n+1))
    done
fi"#,
    );
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            delayed.commit_batch(
                &[update(&uuid, Priority::M)],
                &CommitOptions::default(),
                state,
            )
        });
        support::wait::wait_until("the first writer's read", || ready.exists());
        let lock = fs::File::open(state.join("history.lock")).unwrap();
        let held = matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock));
        drop(lock);
        let second = scope.spawn(|| {
            tw.commit_batch(
                &[update(&uuid, Priority::H)],
                &CommitOptions::default(),
                state,
            )
        });
        fs::write(&release, []).unwrap();
        assert!(
            ready.exists() && held,
            "the prior read requires the history lock"
        );
        first.join().unwrap().unwrap();
        let batch = second.join().unwrap().unwrap();
        let prior = batch.items[0].prior_state.as_ref().unwrap();
        assert_eq!(prior.priority.as_deref(), Some("M"));
        assert_eq!(peek_last_undo_batch(state).unwrap().unwrap().batch, batch);
    });
    for expected in ["M", "L"] {
        tw.undo_last_batch(state).unwrap().unwrap();
        assert_eq!(
            tw.fetch_task(&uuid).unwrap().unwrap().priority.as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn undo_handles_unavailable_steps_quoted_notes_same_batch_moves_and_native_projects() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let state = &env.state_dir;
    let opts = CommitOptions::default();

    // 1. Native Taskwarrior project names altered by `sanitize_project` (e.g. `team/infra`)
    // can be safely restored by undo without wedging history.
    env.task(&["add", "project:team/infra", "--", "Native project task"]);
    let native_uuid = env.export()[0]["uuid"].as_str().unwrap().to_owned();
    let moved = StructuredItem {
        kind: ItemKind::Update,
        target: Some(native_uuid.clone()),
        project: Some("paper".into()),
        ..todo("")
    };
    let batch = tw.commit_batch(&[moved], &opts, state).unwrap();
    assert!(batch.undo_available());
    tw.undo_last_batch(state).unwrap().unwrap();
    assert_eq!(
        tw.fetch_task(&native_uuid)
            .unwrap()
            .unwrap()
            .project
            .as_deref(),
        Some("team/infra")
    );

    // 2. Same-batch project move followed by an annotation on the same task stays valid under scope.
    env.task(&[&native_uuid, "modify", "project:paper"]);
    let move_then_note = [
        StructuredItem {
            kind: ItemKind::Update,
            target: Some(native_uuid.clone()),
            project: Some("archive".into()),
            ..todo("")
        },
        StructuredItem {
            kind: ItemKind::Annotate,
            target: Some(native_uuid.clone()),
            description: "\"Quoted follow-up\"".into(),
            ..todo("")
        },
    ];
    let batch = tw
        .commit_batch_scoped(&move_then_note, &opts, state, Some("test"), Some("paper"))
        .unwrap();
    assert!(batch.undo_available(), "{batch:?}");
    let report = tw.undo_last_batch(state).unwrap().unwrap();
    assert_eq!(report.reversals, vec![UndoOutcome::Reverted; 2]);
    let restored = tw.fetch_task(&native_uuid).unwrap().unwrap();
    assert_eq!(restored.project.as_deref(), Some("paper"));
    assert!(restored.annotations.is_empty());

    // 3. Duplicate annotation text produces UndoStep::Unavailable paired with a field change:
    // both preview and undo skip it consistently instead of silently partially reverting.
    env.task(&[&native_uuid, "annotate", "--", "Done"]);
    let complete_dup = StructuredItem::complete(&native_uuid, Some("Done"));
    let dup_batch = tw.commit_batch(&[complete_dup], &opts, state).unwrap();
    assert!(!dup_batch.undo_available());
    let preview = tw.preview_undo(state).unwrap().unwrap();
    assert!(matches!(preview.reversals[0], UndoOutcome::Skipped { .. }));
    let actual = tw.undo_last_batch(state).unwrap().unwrap();
    assert!(matches!(actual.reversals[0], UndoOutcome::Skipped { .. }));
    assert_eq!(
        tw.fetch_task(&native_uuid).unwrap().unwrap().status,
        "completed"
    );
}

// ---------------------------------------------------------------------------------------------
// Writes that Taskwarrior saved but then exited non-zero for, conflicting undo history
//, partial undo reports, undo wording, control characters and the
// read-back after creating tasks.
// ---------------------------------------------------------------------------------------------

/// An `on-exit` hook that fails whenever the command changed a task, like a sync hook while
/// offline. Taskwarrior has already saved the change when it runs.
const FAILING_SYNC_HOOK: &str =
    "#!/bin/sh\nif [ -n \"$(cat)\" ]; then echo \"sync failed: offline\"; exit 1; fi\nexit 0\n";

fn annotate(target: &str, note: &str) -> StructuredItem {
    StructuredItem {
        kind: ItemKind::Annotate,
        target: Some(target.into()),
        ..todo(note)
    }
}

fn target_item(kind: ItemKind, target: &str) -> StructuredItem {
    StructuredItem {
        kind,
        target: Some(target.into()),
        ..todo("")
    }
}

fn notes(env: &IsolatedEnv, uuid: &str) -> Vec<String> {
    let row = env
        .export()
        .into_iter()
        .find(|t| t["uuid"] == uuid)
        .unwrap();
    row["annotations"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|n| n["description"].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn row(env: &IsolatedEnv, uuid: &str) -> serde_json::Value {
    env.export()
        .into_iter()
        .find(|t| t["uuid"] == uuid)
        .unwrap()
}

fn assert_saved_with_hook_warning(batch: &taskvoice::testing::UndoBatch) {
    assert!(batch.undo_available(), "{batch:?}");
    let warning = batch.items[0].warning.as_deref().unwrap_or_default();
    assert!(
        warning.contains("sync failed: offline") && warning.contains("exit code"),
        "{warning}"
    );
    assert!(!warning.contains("Some("), "{warning}");
}

#[cfg(unix)]
#[test]
fn targeted_writes_saved_before_a_failing_hook_are_recorded_once_and_undone() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let state = &env.state_dir;
    let opts = CommitOptions::default();
    let uuid = seed(&env);
    env.install_hook("on-exit.sync", FAILING_SYNC_HOOK);

    let batch = tw
        .commit_batch(&[annotate(&uuid, "Cite the 2019 survey")], &opts, state)
        .unwrap();
    assert_saved_with_hook_warning(&batch);
    assert_eq!(notes(&env, &uuid), ["Cite the 2019 survey"]);

    for item in [
        update(&uuid, Priority::H),
        target_item(ItemKind::Start, &uuid),
        target_item(ItemKind::Stop, &uuid),
    ] {
        let batch = tw.commit_batch(&[item], &opts, state).unwrap();
        assert_saved_with_hook_warning(&batch);
    }
    let snooze = DirectChange::Snooze {
        wait: "2099-01-01".into(),
    };
    let batch = tw
        .apply_recorded_change(&uuid, &snooze, &opts, state, "test")
        .unwrap();
    assert_saved_with_hook_warning(&batch);
    let batch = tw
        .commit_batch(
            &[StructuredItem::complete(&uuid, Some("Wrapped up"))],
            &opts,
            state,
        )
        .unwrap();
    assert_saved_with_hook_warning(&batch);
    assert_eq!(
        batch.items[0].undo.as_ref().unwrap().follow_up_notes,
        [taskvoice::testing::AnnotationOutcome::Applied]
    );
    let done = row(&env, &uuid);
    assert_eq!(done["status"], "completed");
    assert_eq!(notes(&env, &uuid), ["Cite the 2019 survey", "Wrapped up"]);

    // Undo every change with the hook still failing: each reversal is saved too.
    for _ in 0..6 {
        let report = tw.undo_last_batch(state).unwrap().unwrap();
        assert_eq!(report.reversals, [UndoOutcome::Reverted], "{report:?}");
        let json = serde_json::to_value(&report).unwrap();
        let warning = json["warnings"][0].as_str().unwrap_or_default();
        assert!(warning.contains("sync failed: offline"), "{json}");
    }
    assert!(tw.undo_last_batch(state).unwrap().is_none());
    let restored = row(&env, &uuid);
    assert_eq!(restored["status"], "pending");
    assert_eq!(restored["priority"], "L");
    assert!(restored.get("wait").is_none() && restored.get("start").is_none());
    assert!(notes(&env, &uuid).is_empty());

    let batch = tw
        .apply_recorded_change(&uuid, &DirectChange::Delete, &opts, state, "test")
        .unwrap();
    assert_saved_with_hook_warning(&batch);
    tw.undo_last_batch(state).unwrap().unwrap();
    assert_eq!(row(&env, &uuid)["status"], "pending");
}

#[cfg(unix)]
#[test]
fn creations_saved_before_a_failing_hook_are_recorded_with_their_notes() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let state = &env.state_dir;
    env.install_hook("on-exit.sync", FAILING_SYNC_HOOK);
    let opts = CommitOptions {
        raw_transcript: Some("remember to write the related work section".into()),
        ..CommitOptions::default()
    };
    let batch = tw
        .commit_batch(&[todo("Write related work")], &opts, state)
        .unwrap();
    assert_saved_with_hook_warning(&batch);
    assert_eq!(
        batch.items[0].undo.as_ref().unwrap().follow_up_notes,
        [taskvoice::testing::AnnotationOutcome::Applied]
    );
    let uuid = batch.items[0].uuid.clone().unwrap();
    assert_eq!(env.export().len(), 1);
    assert_eq!(notes(&env, &uuid).len(), 1);
    let report = tw.undo_last_batch(state).unwrap().unwrap();
    assert_eq!(report.reversals, [UndoOutcome::Reverted]);
    assert_eq!(row(&env, &uuid)["status"], "deleted");
}

/// A new task reaches `on-add` hooks with its notes, in one `task import`: a hook that
/// refuses it stops the batch with nothing of it saved, and a note a hook drops is reported.
#[cfg(unix)]
#[test]
fn on_add_hooks_see_a_new_task_with_its_notes() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let state = &env.state_dir;
    let opts = CommitOptions {
        raw_transcript: Some("book the venue and order the posters".into()),
        ..CommitOptions::default()
    };
    // Refuse a task whose notes mention posters, whatever its title.
    env.install_hook(
        "on-add.policy",
        "#!/bin/sh\nread -r task\ncase \"$task\" in *posters*) echo \"refused by policy\"; exit 1;; esac\necho \"$task\"\n",
    );
    let err = tw
        .commit_batch(&[todo("Book the venue")], &opts, state)
        .unwrap_err();
    assert!(
        matches!(err, TaskwarriorError::CommandFailed { .. }),
        "{err}"
    );
    assert!(env.export().is_empty());
    assert!(peek_last_undo_batch(state).unwrap().is_none());
    env.remove_hook("on-add.policy");

    // A hook that drops the notes, then a failing sync: the task is saved without them.
    env.install_hook(
        "on-add.strip",
        "#!/bin/sh\nread -r task\necho \"$task\" | sed 's/,\"annotations\":\\[[^]]*\\]//'\n",
    );
    env.install_hook("on-exit.sync", FAILING_SYNC_HOOK);
    let batch = tw
        .commit_batch(&[todo("Order the posters")], &opts, state)
        .unwrap();
    let item = &batch.items[0];
    let warning = item.warning.as_deref().unwrap_or_default();
    assert!(
        warning.contains("did not keep an additional annotation"),
        "{warning}"
    );
    assert_eq!(
        item.undo.as_ref().unwrap().follow_up_notes,
        [taskvoice::testing::AnnotationOutcome::Rejected]
    );
    let uuid = item.uuid.clone().unwrap();
    assert!(notes(&env, &uuid).is_empty());
    let report = tw.undo_last_batch(state).unwrap().unwrap();
    assert_eq!(report.reversals, [UndoOutcome::Reverted]);
    assert_eq!(row(&env, &uuid)["status"], "deleted");
}

#[cfg(unix)]
#[test]
fn a_write_a_hook_rejects_is_not_recorded_and_a_rewritten_one_records_real_values() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let state = &env.state_dir;
    let opts = CommitOptions::default();
    let uuid = seed(&env);
    env.install_hook(
        "on-modify.policy",
        "#!/bin/sh\nread -r old\nread -r new\necho \"rejected by policy\"\nexit 1\n",
    );
    let err = tw
        .commit_batch(&[update(&uuid, Priority::H)], &opts, state)
        .unwrap_err();
    assert!(
        matches!(err, TaskwarriorError::CommandFailed { .. }),
        "{err}"
    );
    let message = err.to_string();
    assert!(
        message.contains("rejected by policy") && message.contains("exit code"),
        "{message}"
    );
    assert!(!message.contains("Some("), "{message}");
    assert!(peek_last_undo_batch(state).unwrap().is_none());
    assert_eq!(row(&env, &uuid)["priority"], "L");
    env.remove_hook("on-modify.policy");

    // A hook that rewrites the value, then a failing on-exit hook: what Taskwarrior stored is
    // recorded and undo restores the original.
    env.install_hook(
        "on-modify.shout",
        "#!/bin/sh\nread -r old\nread -r new\necho \"$new\" | sed 's/\"description\":\"lower case\"/\"description\":\"LOWER CASE\"/'\n",
    );
    env.install_hook("on-exit.sync", FAILING_SYNC_HOOK);
    let rename = StructuredItem {
        kind: ItemKind::Update,
        target: Some(uuid.clone()),
        ..todo("lower case")
    };
    let batch = tw.commit_batch(&[rename], &opts, state).unwrap();
    assert_saved_with_hook_warning(&batch);
    assert_eq!(batch.items[0].description, "LOWER CASE");
    assert_eq!(row(&env, &uuid)["description"], "LOWER CASE");
    tw.undo_last_batch(state).unwrap().unwrap();
    assert_eq!(row(&env, &uuid)["description"], "Seed");
}

#[cfg(unix)]
#[test]
fn a_no_op_write_with_a_failing_hook_records_nothing_to_revert() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let state = &env.state_dir;
    let uuid = seed(&env);
    // Fails every `modify`, even one that changes nothing.
    env.install_hook(
        "on-exit.policy",
        "#!/bin/sh\ncat >/dev/null\nfor a in \"$@\"; do case \"$a\" in command:modify) echo \"policy check failed\"; exit 1;; esac; done\nexit 0\n",
    );
    let batch = tw
        .commit_batch(
            &[update(&uuid, Priority::L)],
            &CommitOptions::default(),
            state,
        )
        .unwrap();
    assert!(!batch.undo_available(), "nothing changed: {batch:?}");
    let warning = batch.items[0].warning.as_deref().unwrap_or_default();
    assert!(warning.contains("policy check failed"), "{warning}");
    assert_eq!(row(&env, &uuid)["priority"], "L");
    // Changing a value under the same hook is saved and recorded.
    let batch = tw
        .commit_batch(
            &[update(&uuid, Priority::M)],
            &CommitOptions::default(),
            state,
        )
        .unwrap();
    assert!(batch.undo_available());
    assert_eq!(row(&env, &uuid)["priority"], "M");
}

#[cfg(unix)]
#[test]
fn a_failed_write_that_cannot_be_read_back_stays_uncertain() {
    if !task_installed() {
        return;
    }
    let (env, _) = isolated();
    let state = &env.state_dir;
    let uuid = seed(&env);
    let tw = substitute(
        &env,
        r#"dir=$(dirname "$0")
for arg in "$@"; do
    if [ "$arg" = annotate ]; then task "$@"; touch "$dir/written"; echo "sync failed" >&2; exit 4; fi
    if [ "$arg" = export ] && [ -e "$dir/written" ]; then echo "database locked" >&2; exit 1; fi
done"#,
    );
    let err = tw
        .commit_batch(
            &[annotate(&uuid, "Once"), todo("Later")],
            &CommitOptions::default(),
            state,
        )
        .unwrap_err();
    let TaskwarriorError::MutationUnknown {
        committed_batch,
        remaining,
        reason,
        ..
    } = err
    else {
        panic!("{err}")
    };
    assert!(committed_batch.is_none());
    assert_eq!(remaining.len(), 1);
    assert!(reason.contains("exit code 4"), "{reason}");
    assert!(peek_last_undo_batch(state).unwrap().is_none());
    assert_eq!(notes(&env, &uuid), ["Once"]);
}

#[cfg(unix)]
#[test]
fn someone_elses_change_during_a_failed_write_is_not_taken_for_it() {
    if !task_installed() {
        return;
    }
    let (env, _) = isolated();
    let state = &env.state_dir;
    let uuid = seed(&env);
    // Our annotation is refused, while another program completes the task.
    let completes = substitute(
        &env,
        &format!(
            r#"for arg in "$@"; do
    if [ "$arg" = annotate ]; then task "$1" "$2" rc.confirmation=no rc.verbose=nothing "{uuid}" done; echo refused >&2; exit 4; fi
done"#
        ),
    );
    let err = completes
        .commit_batch(&[annotate(&uuid, "Ours")], &CommitOptions::default(), state)
        .unwrap_err();
    assert!(
        matches!(err, TaskwarriorError::CommandFailed { .. }),
        "{err}"
    );
    assert!(notes(&env, &uuid).is_empty());
    env.task(&[&uuid, "modify", "status:pending"]);

    // Our annotation is refused, while another program adds a different one: unknown, never
    // recorded as ours (undo would remove the other program's note).
    let annotates = substitute(
        &env,
        &format!(
            r#"for arg in "$@"; do
    if [ "$arg" = annotate ]; then task "$1" "$2" rc.confirmation=no rc.verbose=nothing "{uuid}" annotate -- Theirs; echo refused >&2; exit 4; fi
done"#
        ),
    );
    let err = annotates
        .commit_batch(&[annotate(&uuid, "Ours")], &CommitOptions::default(), state)
        .unwrap_err();
    assert!(
        matches!(err, TaskwarriorError::MutationUnknown { .. }),
        "{err}"
    );
    assert!(peek_last_undo_batch(state).unwrap().is_none());
    assert_eq!(notes(&env, &uuid), ["Theirs"]);
}

fn run(env: &IsolatedEnv, args: &[&str]) -> (i32, String, String) {
    let out = env.cmd().args(args).output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[cfg(unix)]
#[tokio::test]
async fn a_captured_annotation_saved_before_a_failing_hook_is_not_queued_or_repeated() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    if !task_installed() {
        return;
    }
    let llm = MockServer::start().await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    env.task(&["add", "project:paper.ablation", "--", "Write related work"]);
    let uuid = env.export()[0]["uuid"].as_str().unwrap().to_owned();
    let reply = serde_json::json!({ "items": [{
        "kind": "annotate", "target": uuid, "description": "Cite the 2019 survey",
        "project": null, "due": null, "priority": null, "tags": []
    }]});
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": { "content": reply.to_string() } }]
        })))
        .mount(&llm)
        .await;
    env.install_hook("on-exit.sync", FAILING_SYNC_HOOK);

    let (code, stdout, stderr) = run(
        &env,
        &[
            "--yes",
            "text",
            "note on related work: cite the 2019 survey",
        ],
    );
    assert_eq!(code, 0, "{stdout}\n{stderr}");
    assert!(
        format!("{stdout}{stderr}").contains("sync failed: offline"),
        "{stdout}\n{stderr}"
    );
    let (_, listed, _) = run(&env, &["retry", "--list", "--json"]);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&listed).unwrap(),
        serde_json::json!([])
    );
    let (code, preview, _) = run(&env, &["--json", "undo", "--dry-run"]);
    assert_eq!(code, 0);
    let preview: serde_json::Value = serde_json::from_str(&preview).unwrap();
    assert_eq!(preview["batch"]["items"][0]["kind"], "annotate");
    assert_eq!(preview["reversals"][0]["status"], "ready");
    run(&env, &["--yes", "retry"]);
    assert_eq!(notes(&env, &uuid), ["Cite the 2019 survey"]);
}

#[cfg(unix)]
#[test]
fn exit_codes_and_signals_are_described_in_words() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let failing = env._tmp.path().join("failing-task");
    for (script, expected) in [
        ("echo boom >&2; exit 4", "exit code 4"),
        ("kill -9 $$", "stopped by signal 9"),
    ] {
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(&failing, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(&failing, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = env
            .cmd()
            .env("TASKVOICE_TASK_BIN", &failing)
            .args(["today", "--plain"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success());
        assert!(stderr.contains(expected), "{stderr}");
        assert!(
            !stderr.contains("Some(") && !stderr.contains("None"),
            "{stderr}"
        );
    }
}

#[test]
fn a_conflicting_newest_batch_can_be_skipped_to_reach_older_ones() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    assert_eq!(run(&env, &["add", "Older task to undo later"]).0, 0);
    let (_, newer, _) = run(&env, &["--json", "add", "Newer task"]);
    let newer: serde_json::Value = serde_json::from_str(&newer).unwrap();
    let newer_uuid = newer["items"][0]["uuid"].as_str().unwrap().to_owned();
    env.task(&[&newer_uuid, "modify", "Newer task, edited by hand"]);
    let journal = fs::read(history_path(&env.state_dir)).unwrap();

    // Without the flag nothing is dropped, and the hint names the flag.
    let (code, _, stderr) = run(&env, &["undo"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("--skip-conflicts"), "{stderr}");
    assert_eq!(fs::read(history_path(&env.state_dir)).unwrap(), journal);

    // The preview says what would be dropped and changes nothing.
    let (code, stdout, _) = run(&env, &["undo", "--dry-run", "--skip-conflicts"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(
        stdout.starts_with(
            "Preview: undo would revert nothing from `taskvoice add` (just now) and drop 1 change from undo history:"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("    would be dropped from undo history: "),
        "{stdout}"
    );
    assert_eq!(fs::read(history_path(&env.state_dir)).unwrap(), journal);

    let (code, stdout, stderr) = run(&env, &["--json", "undo", "--skip-conflicts"]);
    assert_eq!(code, 0, "{stdout}\n{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["reversals"][0]["status"], "dropped");
    assert_eq!(report["complete"], true);

    // The older batch is reachable now; the edited task is untouched.
    let (code, stdout, stderr) = run(&env, &["--json", "undo"]);
    assert_eq!(code, 0, "{stdout}\n{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        report["items"][0]["description"],
        "Older task to undo later"
    );
    let tasks = env.export();
    let pending: Vec<_> = tasks
        .iter()
        .filter(|t| t["status"] == "pending")
        .map(|t| t["description"].as_str().unwrap())
        .collect();
    assert_eq!(pending, ["Newer task, edited by hand"]);
}

#[cfg(unix)]
#[test]
fn skip_conflicts_keeps_changes_whose_reversal_failed_for_another_reason() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let uuid = seed(&env);
    tw.commit_batch(
        &[StructuredItem::complete(&uuid, Some("Check report"))],
        &CommitOptions::default(),
        &env.state_dir,
    )
    .unwrap();
    let refusing = env._tmp.path().join("refusing-task");
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(
            &refusing,
            "#!/bin/sh\nfor arg in \"$@\"; do if [ \"$arg\" = denotate ]; then echo rejected >&2; exit 1; fi; done\nexec task \"$@\"\n",
        )
        .unwrap();
        fs::set_permissions(&refusing, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let out = env
        .cmd()
        .env("TASKVOICE_TASK_BIN", &refusing)
        .args(["undo", "--skip-conflicts"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("--skip-conflicts"), "{stderr}");
    // The note removal is still waiting in the journal.
    let pending = peek_last_undo_batch(&env.state_dir).unwrap().unwrap();
    assert_eq!(pending.batch.items.len(), 1);
    assert_eq!(row(&env, &uuid)["status"], "pending");
    tw.undo_last_batch(&env.state_dir).unwrap().unwrap();
    assert!(notes(&env, &uuid).is_empty());
}

fn two_new_tasks_first_edited(env: &IsolatedEnv) -> (String, String) {
    let tw = TaskwarriorClient::with_isolated_store("task", &env.taskrc, &env.taskdata);
    let opts = CommitOptions {
        default_project: Some("paper.ablation".into()),
        ..CommitOptions::default()
    };
    let batch = tw
        .commit_batch_with_source(
            &[todo("First new task"), todo("Second new task")],
            &opts,
            &env.state_dir,
            Some("text"),
        )
        .unwrap();
    let first = batch.items[0].uuid.clone().unwrap();
    let second = batch.items[1].uuid.clone().unwrap();
    env.task(&[&first, "modify", "First new task (edited)"]);
    (first, second)
}

#[test]
fn a_partial_undo_reports_what_it_reverted_and_refreshes_the_markdown_copy() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let (first, second) = two_new_tasks_first_edited(&env);
    let (code, stdout, stderr) = run(&env, &["--json", "undo"]);
    assert_eq!(code, 1, "{stdout}\n{stderr}");
    assert!(stderr.contains("undo stopped"), "{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["complete"], false);
    assert_eq!(report["items"][1]["uuid"], second.as_str());
    assert_eq!(report["reversals"][0]["status"], "conflict");
    assert_eq!(report["reversals"][1]["status"], "reverted");
    assert_eq!(row(&env, &second)["status"], "deleted");
    assert_eq!(row(&env, &first)["status"], "pending");
    let mirror = fs::read_to_string(env.repo.join(".taskvoice/TASKS.md")).unwrap();
    assert!(mirror.contains("First new task (edited)"), "{mirror}");
    assert!(!mirror.contains("Second new task"), "{mirror}");

    // The human report names the reverted and the remaining change.
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    two_new_tasks_first_edited(&env);
    let (code, stdout, stderr) = run(&env, &["undo"]);
    assert_eq!(code, 1, "{stdout}\n{stderr}");
    assert!(
        stdout.contains("Reverted 1 of 2 changes from your typed capture"),
        "{stdout}"
    );
    assert!(stdout.contains("deleted task: Second new task"), "{stdout}");
    assert!(
        stdout.contains("First new task") && stdout.contains("not reverted"),
        "{stdout}"
    );
}

#[test]
fn undo_text_names_each_change_without_batch_ids_or_warning_signs() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let (_, added, _) = run(&env, &["--json", "add", "Buy oat milk"]);
    let added: serde_json::Value = serde_json::from_str(&added).unwrap();
    let batch_id = added["batch_id"].as_str().unwrap();
    let (code, preview, _) = run(&env, &["undo", "--dry-run"]);
    assert_eq!(code, 0);
    assert_eq!(
        preview.lines().next().unwrap(),
        "Preview: undo would revert 1 change from `taskvoice add` (just now):"
    );
    assert!(
        preview.contains("  - delete task: Buy oat milk"),
        "{preview}"
    );
    assert!(
        !preview.contains('⚠') && !preview.contains(&batch_id[..8]),
        "{preview}"
    );
    let (_, json, _) = run(&env, &["--json", "undo", "--dry-run"]);
    assert!(json.contains(batch_id), "{json}");
    let (_, verbose, _) = run(&env, &["undo", "--dry-run", "--verbose"]);
    assert!(
        verbose.ends_with(&format!("  batch {batch_id}\n")),
        "{verbose}"
    );

    let (code, done, _) = run(&env, &["undo"]);
    assert_eq!(code, 0);
    assert!(
        done.starts_with("✓ Reverted 1 change from `taskvoice add` (just now):"),
        "{done}"
    );
    assert!(done.contains("  - deleted task: Buy oat milk"), "{done}");
    assert!(!done.contains(&batch_id[..8]), "{done}");

    // A completed task has no number to name; a change that altered nothing has nothing to revert.
    env.task(&[
        "add",
        "project:paper.ablation",
        "priority:L",
        "--",
        "Submit camera-ready",
    ]);
    let id = env
        .export()
        .iter()
        .find(|t| t["status"] == "pending")
        .unwrap()["id"]
        .to_string();
    let (code, stdout, stderr) = run(&env, &["done", &id]);
    assert_eq!(code, 0, "{stdout}\n{stderr}");
    let (_, preview, _) = run(&env, &["undo", "--dry-run"]);
    assert!(
        preview.contains("  - reopen task: Submit camera-ready\n"),
        "{preview}"
    );
    run(&env, &["undo"]);
    let tw = TaskwarriorClient::with_isolated_store("task", &env.taskrc, &env.taskdata);
    let uuid = env
        .export()
        .iter()
        .find(|t| t["status"] == "pending")
        .unwrap()["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    tw.commit_batch(
        &[update(&uuid, Priority::L)],
        &CommitOptions::default(),
        &env.state_dir,
    )
    .unwrap();
    let (_, preview, _) = run(&env, &["undo", "--dry-run"]);
    assert!(preview.contains("nothing to revert"), "{preview}");
    assert!(!preview.contains("Already reverted"), "{preview}");
    let (code, done, _) = run(&env, &["undo"]);
    assert_eq!(code, 0, "{done}");
    assert!(done.starts_with("Nothing to revert"), "{done}");
    assert!(!done.contains('✓'), "{done}");
}

/// Taskwarrior gives the number of a closed task to another one, so a receipt that repeated the
/// number a task had when it was closed would point at a different task.
#[test]
fn undo_names_a_task_by_the_number_it_has_now() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let opts = CommitOptions::default();
    for text in ["Fix the test", "Write the section", "Rerun the baseline"] {
        env.task(&["add", "project:paper.ablation", "--", text]);
    }
    let uuid_of = |text: &str| {
        let task = env.export().into_iter().find(|t| t["description"] == text);
        task.unwrap()["uuid"].as_str().unwrap().to_owned()
    };
    let (test, section) = (uuid_of("Fix the test"), uuid_of("Write the section"));
    for (uuid, change) in [
        (&test, DirectChange::Complete),
        (&section, DirectChange::Delete),
    ] {
        tw.apply_recorded_change(uuid, &change, &opts, &env.state_dir, "test")
            .unwrap();
    }
    for (uuid, preview_line, verb, text) in [
        (&section, "restore task", "restored", "Write the section"),
        (&test, "reopen task", "reopened", "Fix the test"),
    ] {
        let (code, preview, _) = run(&env, &["undo", "--dry-run"]);
        assert_eq!(code, 0);
        assert!(
            preview.contains(&format!("  - {preview_line}: {text}\n")),
            "a closed task has no number: {preview}"
        );
        let (code, receipt, stderr) = run(&env, &["undo"]);
        assert_eq!(code, 0, "{stderr}");
        let id = listed_ids(&env)[uuid];
        assert!(
            receipt.contains(&format!("  - {verb} #{id}: {text}\n")),
            "`task list` shows #{id}: {receipt}"
        );
    }

    // A change to an open task that moved up is named by its present number, in JSON too.
    let baseline = uuid_of("Rerun the baseline");
    tw.apply_recorded_change(
        &baseline,
        &DirectChange::Start,
        &opts,
        &env.state_dir,
        "test",
    )
    .unwrap();
    env.task(&[&section, "delete", "rc.confirmation=no"]);
    let id = listed_ids(&env)[&baseline];
    let (_, preview, _) = run(&env, &["undo", "--dry-run"]);
    assert!(
        preview.contains(&format!("  - stop #{id}: Rerun the baseline\n")),
        "{preview}"
    );
    let (_, json, _) = run(&env, &["undo", "--json"]);
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["items"][0]["id"], id, "{json}");
}

/// Undo takes back the newest change of any project, so its header names a project other than
/// the one the command runs in.
#[test]
fn undo_says_which_other_project_a_change_was_in() {
    if !task_installed() {
        return;
    }
    let (env, _) = isolated();
    run(&env, &["add", "Send draft", "-p", "thesis"]);
    let first_line = |args: &[&str]| run(&env, args).1.lines().next().unwrap_or("").to_owned();
    assert_eq!(
        first_line(&["undo", "--dry-run"]),
        "Preview: undo would revert 1 change from `taskvoice add` in thesis (just now):"
    );
    // The same project, or a subproject of it, needs no name.
    assert_eq!(
        first_line(&["undo", "--dry-run", "-p", "thesis"]),
        "Preview: undo would revert 1 change from `taskvoice add` (just now):"
    );
    // For a change to an existing task, the task's project counts, not where `done` ran.
    run(&env, &["done", "1"]);
    assert_eq!(
        first_line(&["undo"]),
        "✓ Reverted 1 change from `taskvoice done` in thesis (just now):"
    );
}

#[test]
fn control_characters_never_reach_taskwarrior_and_old_ones_do_not_break_reads() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let (code, stdout, stderr) = run(
        &env,
        &[
            "add",
            "Fix the \u{1b}[31mred\u{1b}[0m bug\u{7}\twith tab\r\nand newline 😀 e\u{301}",
        ],
    );
    assert_eq!(code, 0, "{stdout}\n{stderr}");
    assert!(!stdout.contains("Could not verify"), "{stdout}");
    assert_eq!(
        env.export()[0]["description"],
        "Fix the red bug with tab and newline 😀 e\u{301}"
    );
    let (code, _, stderr) = run(&env, &["note", "Finding \u{1b}]0;title\u{7}with OSC"]);
    assert_eq!(code, 0, "{stderr}");

    // Model output and MCP calls go through the same planning.
    let (env2, tw) = isolated();
    let uuid = seed(&env2);
    let items = [
        annotate(&uuid, "Note \u{1b}[1mbold\u{1b}[0m\nsecond line"),
        StructuredItem {
            tags: vec!["\u{1b}[31mred".into()],
            project: Some("\u{1b}[32mpaper".into()),
            ..todo("Tagged \u{9b}31mtask")
        },
    ];
    tw.commit_batch(&items, &CommitOptions::default(), &env2.state_dir)
        .unwrap();
    let rows = env2.export();
    let created = rows.iter().find(|t| t["uuid"] != uuid.as_str()).unwrap();
    assert_eq!(created["description"], "Tagged task");
    assert_eq!(created["project"], "paper");
    assert_eq!(created["tags"], serde_json::json!(["red"]));
    assert_eq!(notes(&env2, &uuid), ["Note bold second line"]);

    // Tasks saved with raw control characters by an older version or another tool.
    env.task(&[
        "add",
        "project:paper.ablation",
        "--",
        "Legacy \u{1b}[31mred\u{1b}[0m\u{7} task 😀",
    ]);
    env.task(&[
        "log",
        "project:paper.ablation",
        "+finding",
        "--",
        "Legacy \u{1b}finding",
    ]);
    for args in [
        &["today", "--plain"][..],
        &["status"],
        &["findings"],
        &["--json", "today"],
    ] {
        let (code, stdout, stderr) = run(&env, args);
        assert_eq!(code, 0, "{args:?}: {stderr}");
        assert!(!stdout.contains('\u{1b}'), "{args:?}: {stdout:?}");
    }
    let (_, today, _) = run(&env, &["today", "--plain"]);
    assert!(today.contains("Legacy") && today.contains('😀'), "{today}");

    // Undo restores an old description as clean text.
    let legacy = TaskwarriorClient::with_isolated_store("task", &env.taskrc, &env.taskdata);
    let rows = legacy.export_tasks(None, Some("pending"), None).unwrap();
    let old = rows
        .iter()
        .find(|t| t.description.starts_with("Legacy"))
        .unwrap();
    assert!(old.description.contains('\u{1b}'));
    let rename = StructuredItem {
        kind: ItemKind::Update,
        target: Some(old.uuid.clone()),
        ..todo("Renamed")
    };
    legacy
        .commit_batch(&[rename], &CommitOptions::default(), &env.state_dir)
        .unwrap();
    legacy.undo_last_batch(&env.state_dir).unwrap().unwrap();
    let restored = legacy.fetch_task(&old.uuid).unwrap().unwrap();
    assert_eq!(restored.description, "Legacy red task 😀");
}

#[cfg(unix)]
#[test]
fn the_lookup_after_creating_tasks_is_retried_once_and_its_failure_named() {
    if !task_installed() {
        return;
    }
    let (env, _) = isolated();
    let state = &env.state_dir;
    // The first export after a creation fails, the second succeeds.
    let flaky = substitute(
        &env,
        r#"dir=$(dirname "$0")
for arg in "$@"; do
    if [ "$arg" = import ]; then rm -f "$dir/failed-once"; task "$@"; s=$?; touch "$dir/added"; exit $s; fi
    if [ "$arg" = export ] && [ -e "$dir/added" ] && [ ! -e "$dir/failed-once" ]; then touch "$dir/failed-once"; echo busy >&2; exit 1; fi
done"#,
    );
    let batch = flaky
        .commit_batch(&[todo("Recorded once")], &CommitOptions::default(), state)
        .unwrap();
    assert!(batch.undo_available(), "{batch:?}");
    assert_eq!(flaky.call_count(), 3, "one write and two lookups");

    let broken = substitute(
        &env,
        r#"for arg in "$@"; do
    if [ "$arg" = export ]; then echo "database is locked" >&2; exit 1; fi
done"#,
    );
    let batch = broken
        .commit_batch(&[todo("Unverified")], &CommitOptions::default(), state)
        .unwrap();
    assert!(!batch.undo_available());
    let warning = batch.items[0].warning.as_deref().unwrap();
    assert!(
        warning.contains("reading it back") && warning.contains("database is locked"),
        "{warning}"
    );
    let silent = substitute(
        &env,
        r#"for arg in "$@"; do
    if [ "$arg" = export ]; then echo "[]"; exit 0; fi
done"#,
    );
    let batch = silent
        .commit_batch(&[todo("Not listed")], &CommitOptions::default(), state)
        .unwrap();
    let missing = batch.items[0].warning.as_deref().unwrap();
    assert!(missing.contains("did not list it"), "{missing}");
    assert_ne!(missing, warning);
}

#[cfg(unix)]
#[test]
fn a_refusal_printed_only_on_stdout_still_explains_itself() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    let state = &env.state_dir;
    let uuid = seed(&env);
    // A refusal Taskwarrior explains only on stdout, for a change that would apply.
    let refusing = substitute(
        &env,
        r#"for arg in "$@"; do
    if [ "$arg" = modify ]; then echo "Modification refused by the wrapper."; exit 1; fi
done"#,
    );
    let err = refusing
        .commit_batch(
            &[update(&uuid, Priority::H)],
            &CommitOptions::default(),
            state,
        )
        .unwrap_err();
    assert!(
        matches!(err, TaskwarriorError::CommandFailed { .. }),
        "{err}"
    );
    assert!(
        err.to_string()
            .ends_with("(exit code 1): Modification refused by the wrapper."),
        "{err}"
    );
    assert!(peek_last_undo_batch(state).unwrap().is_none());

    // Taskwarrior's own stdout-only refusal: starting an active task. The task already is what
    // was asked, so the change is recorded with nothing to revert, and the message is kept.
    env.task(&[&uuid, "start"]);
    let batch = tw
        .commit_batch(
            &[target_item(ItemKind::Start, &uuid)],
            &CommitOptions::default(),
            state,
        )
        .unwrap();
    assert!(!batch.undo_available());
    let warning = batch.items[0].warning.as_deref().unwrap();
    assert!(warning.contains("already started"), "{warning}");
}

/// Working IDs as `task list` shows them next: the export collects garbage first.
fn listed_ids(env: &IsolatedEnv) -> std::collections::HashMap<String, u64> {
    let out = env.task(&["rc.gc=1", "status:pending", "export"]);
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
    rows.into_iter()
        .map(|t| {
            (
                t["uuid"].as_str().unwrap().to_owned(),
                t["id"].as_u64().unwrap(),
            )
        })
        .collect()
}

#[test]
fn receipt_ids_match_the_task_list_after_a_batch_that_also_closes_a_task() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();
    for text in ["Send draft", "Update table", "Rerun baseline", "Book room"] {
        env.task(&["add", "--", text]);
    }
    let uuid_of = |text: &str| {
        env.export()
            .into_iter()
            .find(|t| t["description"] == text)
            .unwrap()["uuid"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (draft, rerun) = (uuid_of("Send draft"), uuid_of("Rerun baseline"));
    let batch = tw
        .commit_batch(
            &[
                target_item(ItemKind::Complete, &draft),
                todo("Write the summary"),
                update(&rerun, Priority::H),
            ],
            &CommitOptions::default(),
            &env.state_dir,
        )
        .unwrap_or_else(|err| panic!("{err}"));
    let listed = listed_ids(&env);
    let created = batch.items[1].uuid.clone().unwrap();
    // What the receipt shows for the tasks that stay open is what `task list` shows now.
    assert_eq!(batch.items[1].id, listed.get(&created).copied());
    assert_eq!(batch.items[2].id, listed.get(&rerun).copied());
    assert_eq!(batch.items[1].id, Some(4), "{listed:?}");
    assert_eq!(batch.items[2].id, Some(2), "{listed:?}");
    // A closed task keeps the number it had when it was named.
    assert_eq!(batch.items[0].id, Some(1));
    assert!(batch.undo_available());
    // Undo still deletes the new task and reopens the closed one.
    tw.undo_last_batch(&env.state_dir).unwrap().unwrap();
    let open: Vec<String> = env
        .export()
        .into_iter()
        .filter(|t| t["status"] == "pending")
        .map(|t| t["description"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(open.len(), 4, "{open:?}");
    assert!(!open.iter().any(|d| d == "Write the summary"), "{open:?}");
}

#[cfg(unix)]
#[test]
fn clean_exit_hook_dropping_annotation_warns_and_non_iso_or_recurring_config_still_works() {
    if !task_installed() {
        return;
    }
    let (env, tw) = isolated();

    // A clean-exit on-add hook that drops annotations must surface a warning during read-back.
    env.install_hook(
        "on-add.strip-notes",
        "#!/usr/bin/env python3\nimport json, sys\nt = json.loads(sys.stdin.readline())\nt.pop('annotations', None)\nprint(json.dumps(t))\n",
    );
    let opts = CommitOptions {
        raw_transcript: Some("extra context that the hook strips".into()),
        ..CommitOptions::default()
    };
    let batch = tw
        .commit_batch(&[todo("Hooked task")], &opts, &env.state_dir)
        .unwrap();
    let item = &batch.items[0];
    assert!(
        item.warning
            .as_deref()
            .is_some_and(|w| w.contains("did not keep") || w.contains("annotation")),
        "expected warning when on-add hook dropped annotation: {item:?}"
    );
    env.remove_hook("on-add.strip-notes");

    // `date.iso=no` and `recurrence.confirmation=yes` in taskrc must not break writes or cascade.
    let rc = fs::read_to_string(&env.taskrc).unwrap();
    fs::write(
        &env.taskrc,
        format!("{rc}date.iso=no\nrecurrence.confirmation=yes\n"),
    )
    .unwrap();

    let mut dated = todo("Non-ISO date task");
    dated.due = Some("2027-01-15T09:30:00".into());
    let batch = tw
        .commit_batch(&[dated], &CommitOptions::default(), &env.state_dir)
        .unwrap();
    assert!(batch.items[0].uuid.is_some());

    // Create a recurring task and materialize its child instance, then update the child.
    env.task(&["add", "due:tomorrow", "recur:weekly", "Weekly check"]);
    // Running a report generates the first recurring child instance.
    env.task(&["list"]);
    let child_uuid = env
        .export()
        .into_iter()
        .find(|t| t["status"] == "pending" && t.get("parent").is_some())
        .expect("recurring child instance")["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    let batch = tw
        .commit_batch(
            &[update(&child_uuid, Priority::H)],
            &CommitOptions::default(),
            &env.state_dir,
        )
        .unwrap();
    assert!(batch.undo_available());
    tw.undo_last_batch(&env.state_dir).unwrap().unwrap();
}
