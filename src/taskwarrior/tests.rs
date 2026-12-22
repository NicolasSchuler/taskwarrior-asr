//! Contract tests using only synthetic stores.
use crate::domain::{
    CommitOptions, CommittedKind, DirectChange, InputError, ItemKind, PatchField, Priority,
    StructuredItem, TW_UTC_FORMAT, TaskPatch, TaskUpdate, TwTask, clean_task_text, normalize_due,
    normalize_due_in_tz, sanitize_project, sanitize_tag, validate_task_identifier,
};
use crate::history::journal::{
    HISTORY_TRIM_MARGIN, MAX_HISTORY_LINES, append_undo_batch, pop_last_undo_batch,
    read_history_lines, remove_undo_batch_unlocked,
};
use crate::history::{
    CommittedItem, UndoBatch, UndoBatchReport, UndoEffect, history_path, peek_last_undo_batch,
};
use crate::planning::{build_item_args, format_transcript_annotation, plan_batch};
use crate::state::ensure_private_dir;
use chrono::{Local, NaiveDateTime, TimeZone, Utc};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::*;
use tempfile::TempDir;

/// A file named `task` in `dir` with the given mode; never run.
#[cfg(unix)]
fn substitute_task(dir: &Path, mode: u32) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(dir).unwrap();
    let bin = dir.join("task");
    fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(mode)).unwrap();
    bin
}

#[cfg(unix)]
#[test]
fn task_missing_from_path_is_found_in_the_well_known_install_locations() {
    let tmp = TempDir::new().unwrap();
    let empty_path_dir = tmp.path().join("minimal-path");
    fs::create_dir_all(&empty_path_dir).unwrap();
    let fallback = tmp.path().join("homebrew-bin");
    let fallback_task = substitute_task(&fallback, 0o755);
    let minimal_path = Some(std::env::join_paths([&empty_path_dir]).unwrap());

    // A hotkey daemon's minimal PATH lacks `task`: the install location is used instead.
    assert_eq!(
        resolve_task_bin(None, minimal_path.clone(), std::slice::from_ref(&fallback)),
        fallback_task
    );
    // No PATH at all behaves the same.
    assert_eq!(
        resolve_task_bin(None, None, std::slice::from_ref(&fallback)),
        fallback_task
    );

    // `task` on PATH keeps the bare name, so the lookup happens exactly as before.
    let on_path_dir = tmp.path().join("user-bin");
    substitute_task(&on_path_dir, 0o755);
    let path_with_task = Some(std::env::join_paths([&empty_path_dir, &on_path_dir]).unwrap());
    assert_eq!(
        resolve_task_bin(None, path_with_task, std::slice::from_ref(&fallback)),
        PathBuf::from("task")
    );

    // TASKVOICE_TASK_BIN wins over everything; a blank value is ignored.
    let pinned = tmp.path().join("pinned/task");
    assert_eq!(
        resolve_task_bin(
            Some(pinned.clone().into_os_string()),
            minimal_path.clone(),
            std::slice::from_ref(&fallback)
        ),
        pinned
    );
    assert_eq!(
        resolve_task_bin(
            Some(" ".into()),
            minimal_path.clone(),
            std::slice::from_ref(&fallback)
        ),
        fallback_task
    );

    // A non-executable file is not a match; nothing found keeps the name for a NotFound error.
    let not_executable = tmp.path().join("not-executable");
    substitute_task(&not_executable, 0o644);
    assert_eq!(
        resolve_task_bin(None, minimal_path, &[not_executable]),
        PathBuf::from("task")
    );

    // The resolved absolute path of a client pointed at a path is that path.
    let client = TaskwarriorClient {
        task_bin: fallback_task.clone(),
        ..TaskwarriorClient::default()
    };
    assert_eq!(client.resolved_bin_path(), Some(fallback_task));
    let missing = TaskwarriorClient {
        task_bin: tmp.path().join("no-such-task"),
        ..TaskwarriorClient::default()
    };
    assert_eq!(missing.resolved_bin_path(), None);
}

#[test]
fn normalize_due_handles_date_only_datetimes_and_dst_offsets() {
    assert_eq!(
        normalize_due("2026-12-11", "23:59:59").unwrap(),
        "2026-12-11T23:59:59"
    );
    assert_eq!(
        normalize_due("2026-12-11", "18:00:00").unwrap(),
        "2026-12-11T18:00:00"
    );
    assert_eq!(
        normalize_due("2026-12-11T14:30", "23:59:59").unwrap(),
        "2026-12-11T14:30:00"
    );
    // DST fold instants in Europe/Berlin remain distinct UTC timestamps.
    let fold_a = normalize_due("2026-10-25T02:30:00+02:00", "23:59:59").unwrap();
    let fold_b = normalize_due("2026-10-25T02:30:00+01:00", "23:59:59").unwrap();
    assert_ne!(fold_a, fold_b);
    assert_eq!(fold_a, "2026-10-25T00:30:00Z");
    assert_eq!(fold_b, "2026-10-25T01:30:00Z");
    assert!(normalize_due("next Friday", "23:59:59").is_err());
}

#[test]
fn build_item_args_uses_double_dash_safety_global_override_and_wait() {
    let item = StructuredItem {
        kind: ItemKind::Todo,
        description: "Fix due:tomorrow +urgent (x:y) parsing bug".into(),
        target: None,
        project: Some("my / Paper 2026!".into()),
        due: Some("2026-12-11".into()),
        wait: Some("2026-12-08".into()),
        priority: Some(Priority::H),
        tags: vec!["#CUDA".into(), "+gpu kernel".into(), "pending".into()],
    };
    let opts = CommitOptions {
        default_project: Some("fallback".into()),
        default_tags: vec!["research".into()],
        default_due_time: "23:59:59".into(),
        finding_tag: "finding".into(),
        ..Default::default()
    };

    let built = build_item_args(&item, &opts).unwrap();
    assert_eq!(built.project.as_deref(), Some("my-Paper-2026"));
    assert_eq!(built.due.as_deref(), Some("2026-12-11T23:59:59"));
    assert_eq!(built.wait.as_deref(), Some("2026-12-08T09:00:00"));
    assert_eq!(built.tags, vec!["research", "cuda", "gpu_kernel"]);
    assert_eq!(
        built.args,
        vec![
            "add",
            "project:my-Paper-2026",
            "due:2026-12-11T23:59:59",
            "wait:2026-12-08T09:00:00",
            "priority:H",
            "+research",
            "+cuda",
            "+gpu_kernel",
            "--",
            "Fix due:tomorrow +urgent (x:y) parsing bug",
        ]
    );

    // Explicit empty project string means global (`project:` clears any native default.project).
    let global_item = StructuredItem {
        kind: ItemKind::Todo,
        description: "Buy coffee beans".into(),
        target: None,
        project: Some(String::new()),
        due: None,
        wait: None,
        priority: None,
        tags: vec![],
    };
    let built_global = build_item_args(&global_item, &opts).unwrap();
    assert_eq!(built_global.project, None);
    assert!(built_global.args.iter().any(|a| a == "project:"));
}

#[test]
fn finding_routes_to_log_without_priority_and_configurable_tag() {
    let item = StructuredItem {
        kind: ItemKind::Finding,
        description: "Cosine warmup diverged at lr=1e-2".into(),
        target: None,
        project: None,
        due: Some("2026-12-11".into()),
        wait: None,
        priority: Some(Priority::H),
        tags: vec!["ablation".into(), "note".into()],
    };
    let opts = CommitOptions {
        default_project: Some("llm-paper".into()),
        finding_tag: "note".into(),
        ..Default::default()
    };
    let built = build_item_args(&item, &opts).unwrap();
    assert_eq!(built.project.as_deref(), Some("llm-paper"));
    assert_eq!(built.due, None);
    assert_eq!(built.priority, None);
    assert_eq!(built.tags, vec!["note", "ablation"]);
    assert_eq!(
        built.args,
        vec![
            "log",
            "project:llm-paper",
            "+note",
            "+ablation",
            "--",
            "Cosine warmup diverged at lr=1e-2",
        ]
    );
}

#[test]
fn undo_history_exact_batch_removal_and_corrupt_tail_tolerance() {
    let tmp = TempDir::new().unwrap();
    let batch1 = UndoBatch {
        batch_id: "b1".into(),
        timestamp: Utc::now(),
        source: Some("voice".into()),
        project: Some("p1".into()),
        finding_tag: "finding".into(),
        items: vec![],
    };
    let batch2 = UndoBatch {
        batch_id: "b2".into(),
        timestamp: Utc::now(),
        source: Some("mcp".into()),
        project: Some("p2".into()),
        finding_tag: "finding".into(),
        items: vec![],
    };
    append_undo_batch(tmp.path(), &batch1).unwrap();
    append_undo_batch(tmp.path(), &batch2).unwrap();

    // Append a corrupt trailing line; peek must still recover b2.
    let mut f = OpenOptions::new()
        .append(true)
        .open(history_path(tmp.path()))
        .unwrap();
    writeln!(f, "{{\"truncated\": ").unwrap();

    let peeked = peek_last_undo_batch(tmp.path()).unwrap().unwrap();
    assert_eq!(peeked.batch.batch_id, "b2");
    assert_eq!(
        peeked.history_warnings.len(),
        1,
        "corrupt tail must be reported"
    );
    // Removing b1 specifically leaves b2 intact.
    remove_undo_batch_unlocked(tmp.path(), "b1").unwrap();
    assert_eq!(
        pop_last_undo_batch(tmp.path()).unwrap().unwrap().batch_id,
        "b2"
    );
    assert!(pop_last_undo_batch(tmp.path()).unwrap().is_none());
}

#[test]
fn identifier_validation_canonicalizes_uuids_and_blocks_injection() {
    assert_eq!(validate_task_identifier("42").unwrap(), "42");
    assert_eq!(validate_task_identifier("#7").unwrap(), "7");
    // Compact/braced UUID forms are canonicalized to hyphenated lowercase.
    assert_eq!(
        validate_task_identifier("123E4567E89B12D3A456426614174000").unwrap(),
        "123e4567-e89b-12d3-a456-426614174000"
    );
    assert!(validate_task_identifier("0").is_err());
    assert!(validate_task_identifier("1 or 2").is_err());
    assert!(validate_task_identifier("project:foo").is_err());
    assert!(validate_task_identifier("").is_err());
}

#[test]
fn format_due_pill_covers_relative_days_and_clock_times() {
    let now = Local
        .with_ymd_and_hms(2026, 12, 6, 10, 0, 0)
        .single()
        .unwrap();
    assert_eq!(format_due_pill("2026-12-06T23:59:59", now), "Today");
    assert_eq!(format_due_pill("2026-12-06T15:30:00", now), "Today 15:30");
    assert_eq!(format_due_pill("2026-12-07T23:59:59", now), "Tomorrow");
    assert_eq!(format_due_pill("2026-12-05T23:59:59", now), "Yesterday");
    assert_eq!(
        format_due_pill("2026-12-11T23:59:59", now),
        "Fri Dec 11 · in 5d"
    );
    assert_eq!(
        format_due_pill("2026-12-03T23:59:59", now),
        "Thu Dec 03 · 3d ago"
    );
}

#[test]
fn dated_due_pill_always_names_the_day() {
    let now = Local
        .with_ymd_and_hms(2026, 12, 6, 10, 0, 0)
        .single()
        .unwrap();
    assert_eq!(
        format_dated_due_pill("2026-12-06T23:59:59", now),
        "Sun Dec 06 · today"
    );
    assert_eq!(
        format_dated_due_pill("2026-12-06T15:30:00", now),
        "Sun Dec 06 15:30 · today"
    );
    assert_eq!(
        format_dated_due_pill("2026-12-07", now),
        "Mon Dec 07 · tomorrow"
    );
    assert_eq!(
        format_dated_due_pill("2026-12-05T23:59:59", now),
        "Sat Dec 05 · yesterday"
    );
    assert_eq!(
        format_dated_due_pill("2026-12-11T23:59:59", now),
        format_due_pill("2026-12-11T23:59:59", now)
    );
    assert_eq!(
        format_dated_due_pill("2026-12-03T23:59:59", now),
        "Thu Dec 03 · 3d ago"
    );
    assert_eq!(format_dated_due_pill("someday", now), "someday");
}

#[test]
fn real_taskwarrior_exact_project_isolation_annotations_and_undo_if_installed() {
    if !task_available_for_tests(
        "real_taskwarrior_exact_project_isolation_annotations_and_undo_if_installed",
    ) {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let taskrc = tmp.path().join("taskrc");
    let data = tmp.path().join("data");
    let state = tmp.path().join("state");
    fs::create_dir_all(&data).unwrap();
    crate::taskwarrior::write_isolated_taskrc(&taskrc, &data, "");

    let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);

    // Create tasks in `paper`, `paper.sub`, and sibling `paper-private`.
    let opts_paper = CommitOptions {
        default_project: Some("paper".into()),
        finding_tag: "finding".into(),
        raw_transcript: Some("Uh benchmark RoPE on 8xH100 and log OOM note".into()),
        git_ref: Some("main@a1b2c3d".into()),
        ..Default::default()
    };
    let batch = tw
        .commit_batch(
            &[
                StructuredItem {
                    kind: ItemKind::Todo,
                    description: "Benchmark RoPE".into(),
                    target: None,
                    project: None,
                    due: Some("2026-12-20".into()),
                    wait: None,
                    priority: Some(Priority::H),
                    tags: vec!["gpu".into()],
                },
                StructuredItem {
                    kind: ItemKind::Finding,
                    description: "Batch 64 OOMed".into(),
                    target: None,
                    project: None,
                    due: None,
                    wait: None,
                    priority: Some(Priority::H), // must be cleared on Finding receipt
                    tags: vec![],
                },
            ],
            &opts_paper,
            &state,
        )
        .unwrap();
    assert_eq!(batch.items.len(), 2);
    assert!(batch.items[0].id.is_some());
    assert_eq!(batch.items[1].priority, None);

    // Sibling project `paper-private` must not leak into the `paper` export.
    tw.commit_item(
        &StructuredItem {
            kind: ItemKind::Todo,
            description: "Secret sibling task".into(),
            target: None,
            project: Some("paper-private".into()),
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        },
        &CommitOptions::default(),
    )
    .unwrap();
    // Subproject `paper.sub` matches `paper`.
    tw.commit_item(
        &StructuredItem {
            kind: ItemKind::Todo,
            description: "Subproject ablation".into(),
            target: None,
            project: Some("paper.sub".into()),
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        },
        &CommitOptions::default(),
    )
    .unwrap();

    let exported_paper = tw
        .export_tasks(Some("paper"), Some("pending"), None)
        .unwrap();
    assert_eq!(exported_paper.len(), 2);
    assert!(
        exported_paper
            .iter()
            .any(|t| t.description == "Benchmark RoPE")
    );
    assert!(
        exported_paper
            .iter()
            .any(|t| t.description == "Subproject ablation")
    );
    assert!(
        !exported_paper
            .iter()
            .any(|t| t.description == "Secret sibling task")
    );

    // The git and transcript annotations landed on the finding.
    let findings = tw
        .export_tasks(Some("paper"), Some("completed"), Some("finding"))
        .unwrap();
    assert_eq!(findings.len(), 1);
    assert!(
        findings[0]
            .annotations
            .iter()
            .any(|a| a.description == "git: main@a1b2c3d")
    );

    // Verify start / stop / snooze / no-op update rejection.
    let todo_uuid = batch.items[0].uuid.as_deref().unwrap();
    assert!(
        tw.update_task(todo_uuid, &TaskUpdate::default(), "23:59:59")
            .is_err()
    );
    tw.start_task(todo_uuid).unwrap();
    assert!(tw.fetch_task(todo_uuid).unwrap().unwrap().is_active());
    tw.stop_task(todo_uuid).unwrap();
    assert!(!tw.fetch_task(todo_uuid).unwrap().unwrap().is_active());

    // Undo the initial batch cleanly.
    let undone = tw.undo_last_batch(&state).unwrap().unwrap();
    assert_eq!(undone.batch.items.len(), 2);
    assert!(undone.history_warnings.is_empty());
}

#[test]
fn format_transcript_annotation_normalizes_and_deduplicates() {
    assert_eq!(
        format_transcript_annotation("  uh buy\nmilk tomorrow  ", "Buy milk"),
        Some("transcript: uh buy milk tomorrow".into())
    );
    assert_eq!(format_transcript_annotation("Buy milk", "buy milk"), None);
    assert_eq!(format_transcript_annotation("   ", "Buy milk"), None);
}

#[test]
fn normalize_due_in_tz_rejects_nonexistent_dst_spring_forward_wall_time() {
    #[derive(Clone, Copy, Debug)]
    struct SpringForwardTz;

    impl TimeZone for SpringForwardTz {
        type Offset = chrono::FixedOffset;

        fn from_offset(_offset: &Self::Offset) -> Self {
            Self
        }

        fn offset_from_local_date(
            &self,
            _local: &chrono::NaiveDate,
        ) -> chrono::MappedLocalTime<Self::Offset> {
            chrono::MappedLocalTime::Single(chrono::FixedOffset::east_opt(3600).unwrap())
        }

        fn offset_from_local_datetime(
            &self,
            local: &NaiveDateTime,
        ) -> chrono::MappedLocalTime<Self::Offset> {
            // Simulate a DST spring-forward gap on 2026-03-29 02:00..03:00.
            let gap_start =
                NaiveDateTime::parse_from_str("2026-03-29T02:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();
            let gap_end =
                NaiveDateTime::parse_from_str("2026-03-29T03:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();
            if *local >= gap_start && *local < gap_end {
                chrono::MappedLocalTime::None
            } else {
                chrono::MappedLocalTime::Single(chrono::FixedOffset::east_opt(3600).unwrap())
            }
        }

        fn offset_from_utc_date(&self, _utc: &chrono::NaiveDate) -> Self::Offset {
            chrono::FixedOffset::east_opt(3600).unwrap()
        }

        fn offset_from_utc_datetime(&self, _utc: &NaiveDateTime) -> Self::Offset {
            chrono::FixedOffset::east_opt(3600).unwrap()
        }
    }

    let err = normalize_due_in_tz("2026-03-29T02:30:00", "23:59:59", &SpringForwardTz).unwrap_err();
    assert!(matches!(err, InputError::InvalidDue { .. }));
    let ok = normalize_due_in_tz("2026-03-29T03:30:00", "23:59:59", &SpringForwardTz).unwrap();
    assert_eq!(ok, "2026-03-29T03:30:00");
}

#[test]
fn history_torn_tail_survives_append_and_undo_reverts_newest_batch() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let b1 = UndoBatch {
        batch_id: "batch-1".into(),
        timestamp: Utc::now(),
        project: None,
        finding_tag: "finding".into(),
        source: Some("test".into()),
        items: vec![],
    };
    let b2 = UndoBatch {
        batch_id: "batch-2".into(),
        timestamp: Utc::now(),
        project: None,
        finding_tag: "finding".into(),
        source: Some("test".into()),
        items: vec![],
    };

    append_undo_batch(state, &b1).unwrap();
    // Inject an unterminated corrupt JSON fragment (no trailing newline).
    let mut f = fs::OpenOptions::new()
        .append(true)
        .open(history_path(state))
        .unwrap();
    f.write_all(b"{\"batch_id\":\"torn-tail-no-newline")
        .unwrap();
    drop(f);

    append_undo_batch(state, &b2).unwrap();
    let popped = pop_last_undo_batch(state).unwrap().unwrap();
    assert_eq!(popped.batch_id, "batch-2");
    let prev = peek_last_undo_batch(state).unwrap().unwrap();
    assert_eq!(prev.batch.batch_id, "batch-1");
    // The torn fragment now sits after batch-1, so acting on batch-1 must say so.
    assert_eq!(prev.history_warnings.len(), 1);
}

/// A store whose taskrc sets `default.project=work`, so that a test can prove `--global`
/// overrides it: `(directory, client, state directory)`.
fn store_with_default_project_work() -> (TempDir, TaskwarriorClient, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let data = tmp.path().join("data");
    let state = tmp.path().join("state");
    let taskrc = tmp.path().join("taskrc");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&state).unwrap();
    crate::taskwarrior::write_isolated_taskrc(&taskrc, &data, "default.project=work\n");
    let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
    (tmp, tw, state)
}

/// "Buy milk globally" (priority L, tag `errand`), committed with `--global` while the default
/// project is `work`: its UUID.
fn commit_global_milk_task(tw: &TaskwarriorClient, state: &Path) -> String {
    // `--global` (`project: Some("")`) clears `default.project=work` cleanly.
    let global_opts = CommitOptions {
        default_project: Some("work".into()),
        ..Default::default()
    };
    let global_batch = tw
        .commit_batch_with_source(
            &[StructuredItem {
                kind: ItemKind::Todo,
                description: "Buy milk globally".into(),
                target: None,
                project: Some(String::new()),
                due: None,
                wait: None,
                priority: Some(Priority::L),
                tags: vec!["errand".into()],
            }],
            &global_opts,
            state,
            Some("test"),
        )
        .unwrap();
    global_batch.items[0].uuid.clone().unwrap()
}

#[test]
fn precommit_validation_rejects_a_batch_with_an_invalid_item_before_any_write() {
    if !task_available_for_tests(
        "precommit_validation_rejects_a_batch_with_an_invalid_item_before_any_write",
    ) {
        return;
    }
    let (_tmp, tw, state) = store_with_default_project_work();

    // Pre-commit validation rejects [valid Todo, empty Update] with no Taskwarrior write.
    let invalid_batch = vec![
        StructuredItem {
            kind: ItemKind::Todo,
            description: "Should never be created".into(),
            target: None,
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        },
        StructuredItem {
            kind: ItemKind::Update,
            description: String::new(),
            target: Some("1".into()),
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        },
    ];
    assert!(
        tw.commit_batch_with_source(&invalid_batch, &CommitOptions::default(), &state, None)
            .is_err()
    );
    assert!(
        tw.export_tasks(None, Some("pending"), None)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn global_capture_clears_the_native_default_project() {
    if !task_available_for_tests("global_capture_clears_the_native_default_project") {
        return;
    }
    let (_tmp, tw, state) = store_with_default_project_work();
    let global_uuid = commit_global_milk_task(&tw, &state);
    let fetched_global = tw.fetch_task(&global_uuid).unwrap().unwrap();
    assert_eq!(
        fetched_global.project, None,
        "--global must clear default.project"
    );
}

#[test]
fn a_mixed_project_batch_never_annotates_the_raw_transcript() {
    if !task_available_for_tests("a_mixed_project_batch_never_annotates_the_raw_transcript") {
        return;
    }
    let (_tmp, tw, state) = store_with_default_project_work();

    // Mixed-project batch suppresses `raw_transcript` annotation to prevent cross-project leaks.
    let mixed_opts = CommitOptions {
        default_project: Some("alpha".into()),
        raw_transcript: Some("secret alpha and beta combined speech".into()),
        ..Default::default()
    };
    let mixed = tw
        .commit_batch_with_source(
            &[
                StructuredItem {
                    kind: ItemKind::Todo,
                    description: "Alpha task".into(),
                    target: None,
                    project: Some("alpha".into()),
                    due: None,
                    wait: None,
                    priority: None,
                    tags: vec![],
                },
                StructuredItem {
                    kind: ItemKind::Todo,
                    description: "Beta task".into(),
                    target: None,
                    project: Some("beta".into()),
                    due: None,
                    wait: None,
                    priority: None,
                    tags: vec![],
                },
            ],
            &mixed_opts,
            &state,
            Some("test"),
        )
        .unwrap();
    for item in &mixed.items {
        let t = tw
            .fetch_task(item.uuid.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert!(
            t.annotations.is_empty(),
            "mixed-project batch must suppress raw_transcript annotation"
        );
    }
}

#[test]
fn undo_reverts_an_update_an_annotation_and_a_start_exactly() {
    if !task_available_for_tests("undo_reverts_an_update_an_annotation_and_a_start_exactly") {
        return;
    }
    let (_tmp, tw, state) = store_with_default_project_work();
    let global_uuid = commit_global_milk_task(&tw, &state);

    // Undo reverts Update, Annotate and Start.
    tw.commit_batch_with_source(
        &[
            StructuredItem {
                kind: ItemKind::Update,
                description: "Updated milk task".into(),
                target: Some(global_uuid.clone()),
                project: None,
                due: None,
                wait: None,
                priority: Some(Priority::H),
                tags: vec!["urgent".into()],
            },
            StructuredItem {
                kind: ItemKind::Annotate,
                description: "Remember oat milk".into(),
                target: Some(global_uuid.clone()),
                project: None,
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
            StructuredItem {
                kind: ItemKind::Start,
                description: String::new(),
                target: Some(global_uuid.clone()),
                project: None,
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
        ],
        &CommitOptions::default(),
        &state,
        Some("test"),
    )
    .unwrap();

    let modified = tw.fetch_task(&global_uuid).unwrap().unwrap();
    assert_eq!(modified.description, "Updated milk task");
    assert_eq!(modified.priority.as_deref(), Some("H"));
    assert!(modified.is_active());
    assert!(
        modified
            .annotations
            .iter()
            .any(|a| a.description == "Remember oat milk")
    );

    // Undo restores description, priority and tags, removes the annotation and stops the timer.
    let undone = tw.undo_last_batch(&state).unwrap().unwrap();
    assert_eq!(undone.batch.items.len(), 3);
    assert!(undone.batch.items.iter().all(|i| i.warning.is_none()));
    let restored = tw.fetch_task(&global_uuid).unwrap().unwrap();
    assert_eq!(restored.description, "Buy milk globally");
    assert_eq!(restored.priority.as_deref(), Some("L"));
    assert!(!restored.is_active());
    assert!(
        !restored
            .annotations
            .iter()
            .any(|a| a.description == "Remember oat milk")
    );
}

fn todo(description: &str) -> StructuredItem {
    StructuredItem {
        kind: ItemKind::Todo,
        description: description.into(),
        target: None,
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: vec![],
    }
}

#[test]
fn global_assignment_overrides_native_default_for_both_creates() {
    if !task_available_for_tests("global_assignment_overrides_native_default_for_both_creates") {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let (tw, rc, data, state) = isolated_store(&tmp);
    crate::taskwarrior::write_isolated_taskrc(&rc, &data, "default.project=work\n");
    let finding = StructuredItem {
        kind: ItemKind::Finding,
        ..todo("A global finding")
    };
    let committed = tw
        .commit_batch(
            &[todo("A global task"), finding],
            &CommitOptions::default(),
            &state,
        )
        .unwrap();
    for item in committed.items {
        let stored = tw
            .fetch_task(item.uuid.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(stored.project, None);
        assert_eq!(stored.project, item.project);
    }
}

#[test]
fn invalid_explicit_assignment_cannot_silently_inherit_the_project() {
    let mut item = todo("Separate projects");
    item.project = Some("+++".into());
    let options = CommitOptions {
        default_project: Some("work".into()),
        ..Default::default()
    };
    assert!(build_item_args(&item, &options).is_err());
}

#[test]
fn undo_an_update_leaves_an_independent_native_edit_intact() {
    if !task_available_for_tests("undo_an_update_leaves_an_independent_native_edit_intact") {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let (tw, _, _, state) = isolated_store(&tmp);
    let opts = CommitOptions::default();
    let uuid = tw
        .commit_item(&todo("Initial title"), &opts)
        .unwrap()
        .uuid
        .unwrap();
    let change = DirectChange::Update(TaskUpdate {
        patch: TaskPatch {
            priority: PatchField::Set(Priority::H),
            ..TaskPatch::default()
        },
        note: None,
    });
    tw.apply_recorded_change(&uuid, &change, &opts, &state, "priority")
        .unwrap();
    tw.update_task(
        &uuid,
        &TaskUpdate {
            patch: TaskPatch {
                description: Some("Later title".into()),
                add_tags: vec!["later".into()],
                ..TaskPatch::default()
            },
            note: None,
        },
        &opts.default_due_time,
    )
    .unwrap();
    tw.undo_last_batch(&state).unwrap().unwrap();
    let current = tw.fetch_task(&uuid).unwrap().unwrap();
    assert_eq!(current.description, "Later title");
    assert_eq!(current.tags, ["later"]);
    assert_eq!(current.priority, None);
}

fn empty_batch(batch_id: &str) -> UndoBatch {
    UndoBatch {
        batch_id: batch_id.into(),
        timestamp: Utc::now(),
        source: Some("test".into()),
        project: None,
        finding_tag: "finding".into(),
        items: vec![],
    }
}

/// A test store whose configuration leaves `hooks.location` at its default would run the hooks
/// in the developer's `~/.task/hooks`: the client refuses it before any `task` runs.
#[test]
#[should_panic(expected = "must set hooks.location to an empty directory")]
fn a_test_store_without_its_own_hook_directory_is_refused() {
    let tmp = TempDir::new().unwrap();
    let taskrc = tmp.path().join("taskrc");
    let data = tmp.path().join("data");
    fs::write(&taskrc, format!("data.location={}\n", data.display())).unwrap();
    TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
}

/// Fresh Taskwarrior store under a temp dir: `(client, taskrc, data_dir, state_dir)`.
fn isolated_store(tmp: &TempDir) -> (TaskwarriorClient, PathBuf, PathBuf, PathBuf) {
    let taskrc = tmp.path().join("taskrc");
    let data = tmp.path().join("data");
    let state = tmp.path().join("state");
    fs::create_dir_all(&data).unwrap();
    crate::taskwarrior::write_isolated_taskrc(&taskrc, &data, "");
    let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
    (tw, taskrc, data, state)
}

#[cfg(unix)]
fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn batch_commit_resolves_distinct_working_ids_for_multiple_todos() {
    if !task_available_for_tests("batch_commit_resolves_distinct_working_ids_for_multiple_todos") {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let (tw, _, _, state) = isolated_store(&tmp);
    let opts = CommitOptions::default();

    let first = tw
        .commit_batch(&[todo("Alpha one"), todo("Alpha two")], &opts, &state)
        .unwrap();
    let second = tw
        .commit_batch(
            &[todo("Beta one"), todo("Beta two"), todo("Beta three")],
            &opts,
            &state,
        )
        .unwrap();

    let mut ids = HashSet::new();
    for item in first.items.iter().chain(&second.items) {
        assert_eq!(item.warning, None, "unexpected warning on {item:?}");
        let id = item.id.unwrap_or_else(|| panic!("missing id on {item:?}"));
        assert!(ids.insert(id), "duplicate id {id}");
    }
    assert_eq!(ids.len(), 5);
}

#[test]
fn sanitizers_keep_unicode_letters_and_still_neutralise_operators() {
    assert_eq!(sanitize_project("Büro").as_deref(), Some("Büro"));
    assert_eq!(sanitize_project("研究").as_deref(), Some("研究"));
    assert_eq!(
        sanitize_project(" Büro /\u{00A0}Ablage ").as_deref(),
        Some("Büro-Ablage")
    );
    assert_eq!(sanitize_tag("Größe").as_deref(), Some("größe"));
    assert_eq!(sanitize_tag("+#Ärger los").as_deref(), Some("ärger_los"));
    // Lowercasing `İ` yields a combining mark, which must not leak into the tag.
    assert_eq!(sanitize_tag("İstanbul").as_deref(), Some("istanbul"));
    // Virtual tags stay rejected regardless of case.
    assert_eq!(sanitize_tag("PENDING"), None);
    assert_eq!(sanitize_tag("+Today"), None);
    assert_eq!(sanitize_project("（）＋"), None);

    let hostile = [
        "x) or (project:y",
        "a b\tc\u{3000}d",
        "due:tomorrow +urgent -x",
        "Büro＋ügé=1 ; rm -rf /",
        "status:pending or 1=1",
        "\"quoted\" 'single' `tick`",
        "a\u{2028}b\u{0085}c",
    ];
    for raw in hostile {
        for clean in [sanitize_project(raw), sanitize_tag(raw)]
            .into_iter()
            .flatten()
        {
            assert!(
                clean
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-')),
                "`{raw}` sanitized to unsafe `{clean}`"
            );
        }
    }
}

#[test]
fn unicode_project_and_tag_round_trip_through_a_real_store() {
    if !task_available_for_tests("unicode_project_and_tag_round_trip_through_a_real_store") {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let (tw, _, _, _) = isolated_store(&tmp);
    let mut item = todo("Aktenordner kaufen");
    item.project = Some("Büro".into());
    item.tags = vec!["Größe".into()];
    let committed = tw.commit_item(&item, &CommitOptions::default()).unwrap();
    assert_eq!(committed.project.as_deref(), Some("Büro"));

    let by_project = tw
        .export_tasks(Some("Büro"), Some("pending"), None)
        .unwrap();
    assert_eq!(by_project.len(), 1);
    assert_eq!(by_project[0].project.as_deref(), Some("Büro"));
    assert_eq!(by_project[0].tags, vec!["größe".to_string()]);
    let by_tag = tw
        .export_tasks(None, Some("pending"), Some("größe"))
        .unwrap();
    assert_eq!(by_tag.len(), 1);
    assert!(tw.list_projects().unwrap().contains(&"Büro".to_string()));
}

#[test]
fn append_trims_history_once_the_cap_is_exceeded_by_the_margin() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    ensure_private_dir(state).unwrap();
    let prefill = MAX_HISTORY_LINES + HISTORY_TRIM_MARGIN - 1;
    let mut lines = String::new();
    for i in 0..prefill {
        lines.push_str(&serde_json::to_string(&empty_batch(&format!("old-{i}"))).unwrap());
        lines.push('\n');
    }
    fs::write(history_path(state), lines).unwrap();
    let ids = || -> Vec<String> {
        read_history_lines(&history_path(state))
            .unwrap()
            .iter()
            .map(|l| serde_json::from_str::<UndoBatch>(l).unwrap().batch_id)
            .collect()
    };

    // Below the threshold the append stays a plain append.
    append_undo_batch(state, &empty_batch("new-1")).unwrap();
    let after_first = ids();
    assert_eq!(after_first.len(), MAX_HISTORY_LINES + HISTORY_TRIM_MARGIN);
    assert_eq!(after_first[0], "old-0");

    // Reaching it trims back to the cap, keeping the newest batches.
    append_undo_batch(state, &empty_batch("new-2")).unwrap();
    let after_second = ids();
    assert_eq!(after_second.len(), MAX_HISTORY_LINES);
    assert_eq!(after_second[after_second.len() - 1], "new-2");
    assert_eq!(after_second[after_second.len() - 2], "new-1");
    assert_eq!(
        after_second[0],
        format!("old-{}", prefill + 2 - MAX_HISTORY_LINES)
    );
    assert_eq!(
        peek_last_undo_batch(state).unwrap().unwrap().batch.batch_id,
        "new-2"
    );
}

#[test]
fn history_lines_in_the_existing_format_still_parse_and_inputs_cannot_say_delete() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state");
    fs::create_dir_all(&state).unwrap();
    // A line exactly as `taskvoice` wrote it before journal kinds existed (including the
    // `done` alias and an update's prior state).
    let line = r#"{"batch_id":"existing-format","timestamp":"2026-12-01T10:00:00Z","source":"record","project":"paper","finding_tag":"finding","items":[{"kind":"todo","id":3,"uuid":"11111111-1111-4111-8111-111111111111","description":"Benchmark RoPE","project":"paper","due":"2026-12-11T23:59:59","priority":"H","tags":["exp"]},{"kind":"update","id":4,"uuid":"22222222-2222-4222-8222-222222222222","description":"Renamed","project":null,"due":null,"priority":null,"tags":[],"prior_state":{"description":"Old","wait":"2026-12-20T09:00:00","priority":"L","tags":["a"],"was_active":false}},{"kind":"done","id":5,"uuid":"33333333-3333-4333-8333-333333333333","description":"Ship it","project":null,"due":null,"priority":null,"tags":[]}]}"#;
    fs::write(history_path(&state), format!("{line}\n")).unwrap();
    let report = peek_last_undo_batch(&state).unwrap().unwrap();
    assert!(report.history_warnings.is_empty());
    let kinds: Vec<CommittedKind> = report.batch.items.iter().map(|i| i.kind).collect();
    assert_eq!(
        kinds,
        [
            CommittedKind::Todo,
            CommittedKind::Update,
            CommittedKind::Complete
        ]
    );
    let prior = report.batch.items[1].prior_state.as_ref().unwrap();
    assert_eq!(prior.wait.as_deref(), Some("2026-12-20T09:00:00"));
    assert_eq!(prior.priority.as_deref(), Some("L"));

    // The journal can say `delete`/`snooze`; the input kind every parser uses cannot.
    for kind in ["delete", "snooze"] {
        assert!(serde_json::from_str::<CommittedKind>(&format!("\"{kind}\"")).is_ok());
        assert!(serde_json::from_str::<ItemKind>(&format!("\"{kind}\"")).is_err());
    }
}

#[test]
fn short_id_never_splits_a_multibyte_character() {
    assert_eq!(short_id("123e4567-e89b-12d3"), "123e4567");
    assert_eq!(short_id("abc"), "abc");
    assert_eq!(short_id(""), "");
    // Eight 2-byte characters plus more: a byte slice at 8 would cut `ü` in half.
    assert_eq!(short_id("aüüüüüüüüü"), "aüüüüüüü");
    assert_eq!(short_id("研究研究研究研究研究"), "研究研究研究研究");
}

#[test]
fn empty_todo_or_finding_description_is_rejected_before_any_write() {
    for kind in [ItemKind::Todo, ItemKind::Finding] {
        let mut item = todo("   ");
        item.kind = kind;
        assert!(matches!(
            build_item_args(&item, &CommitOptions::default()),
            Err(InputError::EmptyDescription)
        ));
    }
    let tmp = TempDir::new().unwrap();
    let tw = TaskwarriorClient::with_isolated_store(
        tmp.path().join("no-such-task"),
        &tmp.path().join("taskrc"),
        &tmp.path().join("data"),
    );
    let err = tw
        .commit_batch(
            &[todo("Valid first"), todo("")],
            &CommitOptions::default(),
            &tmp.path().join("state"),
        )
        .unwrap_err();
    assert!(
        matches!(err, TaskwarriorError::Input(InputError::EmptyDescription)),
        "{err}"
    );
    assert_eq!(
        tw.call_count(),
        0,
        "validation must run before the first write"
    );
}

#[test]
fn missing_binary_reports_cause_once_and_other_spawn_errors_keep_their_cause() {
    let tmp = TempDir::new().unwrap();
    let tw = TaskwarriorClient {
        task_bin: tmp.path().join("no-such-task"),
        ..Default::default()
    };
    let err = tw.check_ready().unwrap_err();
    assert!(matches!(err, TaskwarriorError::NotFound { .. }), "{err}");
    assert!(
        std::error::Error::source(&err).is_none(),
        "the cause is already in the message; a source would print it twice"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let not_executable = tmp.path().join("task-not-executable");
        fs::write(&not_executable, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&not_executable, fs::Permissions::from_mode(0o644)).unwrap();
        let tw = TaskwarriorClient {
            task_bin: not_executable,
            ..Default::default()
        };
        let err = tw.check_ready().unwrap_err();
        match &err {
            TaskwarriorError::Spawn { error, .. } => {
                assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            }
            other => panic!("expected Spawn, got {other:?}"),
        }
        assert!(!err.to_string().contains("not found"), "{err}");
    }
}

#[cfg(unix)]
#[test]
fn completed_since_passes_its_cutoff_to_taskwarrior_with_a_day_of_margin() {
    let tmp = TempDir::new().unwrap();
    let args_file = tmp.path().join("args");
    let script = write_script(
        tmp.path(),
        "task",
        &format!(
            "printf '%s\\n' \"$@\" > '{}'\necho '[]'",
            args_file.display()
        ),
    );
    let tw = TaskwarriorClient {
        task_bin: script,
        ..Default::default()
    };
    let since = Utc.with_ymd_and_hms(2026, 12, 9, 12, 0, 0).unwrap();
    let tasks = tw
        .export_completed_since(Some("paper"), Some("finding"), since)
        .unwrap();
    assert!(tasks.is_empty());
    let args = fs::read_to_string(&args_file).unwrap();
    let args: Vec<&str> = args.lines().collect();
    let filter = "(end.after:1796731200 or entry.after:1796731200)";
    assert!(args.contains(&"status:completed"), "{args:?}");
    assert!(args.contains(&"tags.has:'finding'"), "{args:?}");
    assert_eq!(args[args.len() - 2..], [filter, "export"], "{args:?}");

    // Older lookbacks can predate the range of native date expressions.
    tw.export_completed_since(
        None,
        None,
        Utc.with_ymd_and_hms(1960, 1, 1, 0, 0, 0).unwrap(),
    )
    .unwrap();
    assert!(!fs::read_to_string(args_file).unwrap().contains(".after:"));
}

#[test]
#[cfg(unix)]
fn completed_cutoff_uses_entry_only_when_end_is_absent() {
    let tmp = TempDir::new().unwrap();
    let task_bin = write_script(
        tmp.path(),
        "task",
        r#"cat <<'JSON'
[
  {"uuid":"a","status":"completed","description":"At cutoff","entry":"20260601T000000Z"},
  {"uuid":"b","status":"completed","description":"Before","entry":"20260531T235959Z"},
  {"uuid":"c","status":"completed","description":"Later","entry":"20250501T000000Z","end":"20260601T000001Z"},
  {"uuid":"d","status":"completed","description":"Undated"}
]
JSON"#,
    );
    let tw = TaskwarriorClient {
        task_bin,
        ..Default::default()
    };
    let since = Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap();
    let rows = tw.export_completed_since(None, None, since).unwrap();
    assert_eq!(
        rows.iter().map(|t| t.uuid.as_str()).collect::<Vec<_>>(),
        ["c", "a"]
    );
}

#[test]
#[cfg(unix)]
fn grouped_open_export_counts_each_uuid_once_with_either_wait_representation() {
    let tmp = TempDir::new().unwrap();
    let task_bin = write_script(
        tmp.path(),
        "task",
        r#"cat <<'JSON'
[
  {"uuid":"a","project":"paper","status":"pending","description":"Ready"},
  {"uuid":"a","project":"paper","status":"pending","description":"Ready"},
  {"uuid":"b","project":"paper","status":"waiting","description":"Later"},
  {"uuid":"c","project":"paper","status":"pending","wait":"20990101T000000Z","description":"Deferred"}
]
JSON"#,
    );
    let tw = TaskwarriorClient {
        task_bin,
        ..Default::default()
    };
    let rows = tw.project_summaries().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].open, rows[0].waiting), (1, 2));
}

#[test]
fn grouped_open_export_matches_both_native_status_queries_in_one_call() {
    if !task_available_for_tests("grouped_open_export") {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let (tw, _, _, _) = isolated_store(&tmp);
    for args in [
        vec!["add", "project:paper", "First"],
        vec!["add", "project:paper", "wait:2099-01-01", "Deferred"],
        vec!["add", "project:paper.part", "Nested"],
        vec!["add", "project:paper-other", "Outside"],
    ] {
        let out = tw
            .run_raw(&args.into_iter().map(String::from).collect::<Vec<_>>())
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    let expected: HashSet<_> = ["pending", "waiting"]
        .into_iter()
        .flat_map(|status| tw.export_tasks(Some("paper"), Some(status), None).unwrap())
        .map(|task| task.uuid)
        .collect();
    assert_eq!(expected.len(), 3);
    tw.reset_call_count();
    let grouped = tw.export_open_tasks(Some("paper")).unwrap();
    assert_eq!(tw.call_count(), 1);
    assert_eq!(grouped.len(), expected.len());
    assert_eq!(
        grouped
            .into_iter()
            .map(|task| task.uuid)
            .collect::<HashSet<_>>(),
        expected
    );
    let rows = tw.project_summaries().unwrap();
    assert_eq!(tw.call_count(), 2);
    let paper = rows.iter().find(|row| row.project == "paper").unwrap();
    assert_eq!((paper.open, paper.waiting), (1, 1));
}

#[test]
fn completed_since_matches_filtering_the_full_export_in_rust() {
    if !task_available_for_tests("completed_since_matches_filtering_the_full_export_in_rust") {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let (tw, taskrc, data, _state) = isolated_store(&tmp);
    let since = Utc.with_ymd_and_hms(2025, 6, 1, 0, 0, 0).unwrap();
    let task = |n: u32, end: &str, tags: &[&str], project: &str| {
        serde_json::json!({
            "uuid": format!("00000000-0000-4000-8000-{n:012}"),
            "description": format!("task {n}"),
            "status": "completed",
            "entry": "20200101T000000Z",
            "end": end,
            "tags": tags,
            "project": project,
        })
    };
    // Added oldest first except one, as a long-lived store would hold them.
    let seed = serde_json::json!([
        task(1, "20200102T000000Z", &["finding"], "paper"),
        task(2, "20250530T000000Z", &["finding"], "paper"), // before the day of margin
        task(3, "20250531T230000Z", &["finding"], "paper"), // inside the margin, before the cutoff
        task(4, "20250601T000000Z", &["finding"], "paper"), // exactly at the cutoff
        task(5, "20250601T000001Z", &["finding"], "paper"),
        task(6, "20261201T000000Z", &["finding"], "paper"),
        task(7, "20261202T000000Z", &[], "paper"),
        task(8, "20261203T000000Z", &["finding"], "other"),
        task(9, "20250901T000000Z", &["finding"], "paper.sub"),
        task(10, "20250901T000000Z", &["finding"], "paper-other"),
    ]);
    let mut import = Command::new("task")
        .arg(format!("rc:{}", taskrc.display()))
        .arg(format!("rc.data.location={}", data.display()))
        .args(["rc.confirmation=no", "rc.verbose=nothing", "import", "-"])
        .env("TASKRC", &taskrc)
        .env("TASKDATA", &data)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    import
        .stdin
        .take()
        .unwrap()
        .write_all(seed.to_string().as_bytes())
        .unwrap();
    assert!(import.wait().unwrap().success());

    for (project, tag) in [
        (Some("paper"), Some("finding")),
        (Some("paper"), None),
        (None, Some("finding")),
    ] {
        let mut expected = tw.export_tasks(project, Some("completed"), tag).unwrap();
        let cutoff = since.format(TW_UTC_FORMAT).to_string();
        expected.retain(|t| t.completed_at() >= cutoff.as_str());
        expected.sort_by(|a, b| b.completed_at().cmp(a.completed_at()));
        let actual = tw.export_completed_since(project, tag, since).unwrap();
        let uuids = |tasks: &[TwTask]| tasks.iter().map(|t| t.uuid.clone()).collect::<Vec<_>>();
        assert_eq!(uuids(&actual), uuids(&expected), "{project:?} {tag:?}");
    }

    let paper_findings: Vec<String> = tw
        .export_completed_since(Some("paper"), Some("finding"), since)
        .unwrap()
        .iter()
        .map(|t| t.description.clone())
        .collect();
    assert_eq!(paper_findings, ["task 6", "task 9", "task 5", "task 4"]);

    // The filter Taskwarrior receives already leaves out what is older than the margin.
    let prefiltered = tw
        .export_tasks_filtered(
            Some("paper"),
            Some("completed"),
            Some("finding"),
            Some("(end.after:1748649600 or entry.after:1748649600)"),
        )
        .unwrap();
    let mut prefiltered: Vec<String> = prefiltered.into_iter().map(|t| t.description).collect();
    prefiltered.sort();
    assert_eq!(
        prefiltered,
        ["task 3", "task 4", "task 5", "task 6", "task 9"]
    );
}

/// The configuration file is looked for where Taskwarrior looks: `TASKRC`, then `~/.taskrc`,
/// then the XDG folder.
#[test]
fn the_configuration_file_is_found_where_taskwarrior_looks() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let os = |path: &Path| Some(path.as_os_str().to_owned());
    let find = |taskrc, xdg| process::find_rc_file(taskrc, os(home), xdg);
    let default = home.join(".taskrc");
    let own = home.join("own-taskrc");
    assert_eq!(find(None, None), Some(default.clone()), "nothing exists");
    let xdg_default = home.join(".config/task/taskrc");
    fs::create_dir_all(xdg_default.parent().unwrap()).unwrap();
    fs::write(&xdg_default, "").unwrap();
    assert_eq!(find(None, None), Some(xdg_default));
    let elsewhere = home.join("xdg");
    assert_eq!(find(None, os(&elsewhere)), Some(default.clone()));
    fs::write(&default, "").unwrap();
    assert_eq!(find(None, None), Some(default));
    assert_eq!(find(os(&own), None), Some(own));
    assert_eq!(find(Some("~/own-taskrc".into()), None), None);
    assert_eq!(process::find_rc_file(None, None, None), None);
}

/// Asked with `rc.confirmation=no`, Taskwarrior 2.x creates a missing configuration file without
/// asking, where 3.x refuses. The readiness check must see the missing file on both and leave
/// creating it to the user (DX-9).
#[test]
fn the_readiness_check_reports_a_missing_configuration_file_without_creating_it() {
    if !task_available_for_tests(
        "the_readiness_check_reports_a_missing_configuration_file_without_creating_it",
    ) {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let taskrc = tmp.path().join("missing-taskrc");
    let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &tmp.path().join("data"));
    let err = tw.check_ready().unwrap_err();
    assert!(TaskwarriorClient::lacks_rc_file(&err), "{err}");
    assert!(!taskrc.exists(), "the check created the configuration file");
    assert_eq!(tw.call_count(), 1);
}

#[cfg(unix)]
#[test]
fn hung_task_binary_times_out_within_the_deadline() {
    let tmp = TempDir::new().unwrap();
    // `sleep` runs as a grandchild that keeps the output pipes open after `sh` is killed,
    // like a hung Taskwarrior hook would.
    let script = write_script(tmp.path(), "task", "sleep 5");
    let tw = TaskwarriorClient {
        task_bin: script,
        timeout: Duration::from_millis(300),
        ..Default::default()
    };
    let started = Instant::now();
    let err = tw.check_ready().unwrap_err();
    let elapsed = started.elapsed();
    assert!(
        matches!(err, TaskwarriorError::TimedOut { timeout, .. } if timeout == tw.timeout),
        "{err}"
    );
    assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
}

#[cfg(unix)]
#[test]
fn a_task_that_closes_its_output_and_keeps_running_times_out() {
    let tmp = TempDir::new().unwrap();
    // Both pipes reach end of file at once, but the process itself goes on: the wait for its
    // exit must still end at the deadline.
    let script = write_script(tmp.path(), "task", "exec >&- 2>&-\nsleep 2");
    let tw = TaskwarriorClient {
        task_bin: script,
        timeout: Duration::from_millis(300),
        ..Default::default()
    };
    let started = Instant::now();
    let err = tw.check_ready().unwrap_err();
    assert!(matches!(err, TaskwarriorError::TimedOut { .. }), "{err}");
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );
}

#[cfg(unix)]
#[test]
fn exit_codes_and_output_arrive_from_short_lived_tasks() {
    let tmp = TempDir::new().unwrap();
    let script = write_script(tmp.path(), "task", "echo out\necho err >&2\nexit 7");
    let tw = TaskwarriorClient {
        task_bin: script,
        ..Default::default()
    };
    for _ in 0..20 {
        let out = tw.run_raw(&[]).unwrap();
        assert_eq!(out.status.code(), Some(7));
        assert_eq!(out.stdout, b"out\n");
        assert_eq!(out.stderr, b"err\n");
    }
}

#[cfg(unix)]
#[test]
fn large_output_on_both_pipes_does_not_deadlock() {
    let tmp = TempDir::new().unwrap();
    // Fill stderr before stdout: draining only stdout first would block on a full pipe.
    let script = write_script(
        tmp.path(),
        "task",
        "head -c 2000000 /dev/zero >&2\nhead -c 3000000 /dev/zero\nexit 3",
    );
    let tw = TaskwarriorClient {
        task_bin: script,
        timeout: Duration::from_secs(20),
        ..Default::default()
    };
    let out = tw.run_raw(&[]).unwrap();
    assert_eq!(out.stdout.len(), 3_000_000);
    assert_eq!(out.stderr.len(), 2_000_000);
    assert_eq!(out.status.code(), Some(3));
}

#[cfg(unix)]
#[test]
fn partial_batch_error_carries_the_committed_items() {
    if !task_available_for_tests("partial_batch_error_carries_the_committed_items") {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let (_, taskrc, data, state) = isolated_store(&tmp);
    let failing = write_script(
        tmp.path(),
        "task-failing",
        "input=''\nfor arg in \"$@\"; do [ \"$arg\" = import ] && input=$(cat); done\ncase \"$input $*\" in\n  *\"Third fails\"*) echo \"simulated failure\" >&2; exit 1 ;;\nesac\nif [ -n \"$input\" ]; then printf '%s' \"$input\" | task \"$@\"; exit $?; fi\nexec task \"$@\"",
    );
    let tw = TaskwarriorClient::with_isolated_store(failing, &taskrc, &data);
    let items = [
        todo("First lands"),
        todo("Second lands"),
        todo("Third fails"),
        todo("Fourth never runs"),
    ];
    let err = tw
        .commit_batch(&items, &CommitOptions::default(), &state)
        .unwrap_err();
    let TaskwarriorError::PartialBatch {
        committed_batch,
        remaining,
        history_warning,
        reason,
    } = &err
    else {
        panic!("expected PartialBatch, got {err:?}");
    };
    assert!(
        err.to_string().contains("after committing 2 item(s)"),
        "{err}"
    );
    assert!(reason.contains("simulated failure"), "{reason}");
    assert_eq!(history_warning, &None);
    assert_eq!(remaining.as_slice(), &items[2..]);
    let descriptions: Vec<&str> = committed_batch
        .items
        .iter()
        .map(|i| i.description.as_str())
        .collect();
    assert_eq!(descriptions, ["First lands", "Second lands"]);
    for item in &committed_batch.items {
        let uuid = item.uuid.as_deref().expect("committed item has a UUID");
        assert!(tw.fetch_task(uuid).unwrap().is_some());
        assert!(item.id.is_some(), "working ID resolved for {item:?}");
    }
    // The batch in the error is the one recorded for undo.
    let recorded = peek_last_undo_batch(&state).unwrap().unwrap();
    assert_eq!(&recorded.batch, committed_batch.as_ref());
}

#[test]
fn undo_reports_a_corrupt_trailing_history_line_and_the_batch_it_acted_on() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state");
    append_undo_batch(&state, &empty_batch("older-batch")).unwrap();
    let mut f = OpenOptions::new()
        .append(true)
        .open(history_path(&state))
        .unwrap();
    writeln!(f, "{{\"batch_id\": \"newer-but-corrupt").unwrap();
    drop(f);

    // An empty batch needs no Taskwarrior calls, so no binary is required.
    let tw = TaskwarriorClient {
        task_bin: tmp.path().join("no-such-task"),
        ..Default::default()
    };
    let report = tw.undo_last_batch(&state).unwrap().unwrap();
    assert_eq!(report.batch.batch_id, "older-batch");
    assert_eq!(report.history_warnings.len(), 1);
    assert!(
        report.history_warnings[0].contains("skipped 1 unreadable line"),
        "{:?}",
        report.history_warnings
    );
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["batch_id"], "older-batch");
    assert_eq!(json["history_warnings"].as_array().unwrap().len(), 1);
    // A clean report keeps the plain batch JSON shape.
    let clean = UndoBatchReport {
        batch: empty_batch("clean"),
        history_warnings: vec![],
        warnings: vec![],
        reversals: Vec::new(),
    };
    assert!(
        serde_json::to_value(&clean)
            .unwrap()
            .get("history_warnings")
            .is_none()
    );
}

#[cfg(unix)]
#[test]
fn failed_history_rewrite_after_a_partial_undo_is_reported() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state");
    let mut batch = empty_batch("needs-revert");
    batch.items.push(CommittedItem {
        kind: CommittedKind::Todo,
        id: Some(1),
        uuid: Some("123e4567-e89b-12d3-a456-426614174000".into()),
        description: "Cannot be reverted".into(),
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: vec![],
        annotation: None,
        warning: None,
        prior_state: None,
        undo: Some(UndoEffect::fixture()),
    });
    append_undo_batch(&state, &batch).unwrap();
    // The substitute `task` fails every revert and, after the history lock was taken, makes
    // the state dir read-only so the follow-up history rewrite fails too.
    let script = write_script(
        tmp.path(),
        "task",
        &format!(
            "chmod 500 '{}'\necho simulated revert failure >&2\nexit 1",
            state.display()
        ),
    );
    let tw = TaskwarriorClient {
        task_bin: script,
        ..Default::default()
    };
    let err = tw.undo_last_batch(&state).unwrap_err();
    let rewrite_blocked = fs::write(state.join("probe"), b"").is_err();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    let TaskwarriorError::UndoIncomplete {
        reason,
        history_warnings,
        ..
    } = &err
    else {
        panic!("expected UndoIncomplete, got {err:?}");
    };
    assert!(reason.contains("simulated revert failure"), "{reason}");
    if rewrite_blocked {
        assert_eq!(history_warnings.len(), 1, "{history_warnings:?}");
        assert!(err.to_string().contains("could not record"), "{err}");
    } else {
        // Running as root: permissions do not block the rewrite, so there is nothing to report.
        let _ = writeln!(
            std::io::stderr(),
            "note: read-only directory not enforced (root?); rewrite-failure branch not exercised"
        );
    }
}

#[test]
fn planning_rejects_invalid_text_before_any_native_call() {
    let tmp = TempDir::new().unwrap();
    let (tw, _, _, state) = isolated_store(&tmp);
    let items = [todo("First"), todo("Second\0invalid")];
    let err = tw
        .commit_batch(&items, &CommitOptions::default(), &state)
        .unwrap_err();
    assert!(matches!(
        err,
        TaskwarriorError::Input(InputError::InvalidText)
    ));
    assert_eq!(tw.call_count(), 0);
}

#[test]
fn a_mixed_review_plan_rebuilds_its_annotation_policy_when_selection_changes() {
    let first = todo("First");
    let second = StructuredItem {
        project: Some(String::new()),
        ..todo("Second")
    };
    let opts = CommitOptions {
        default_project: Some("selected".into()),
        raw_transcript: Some("First work, then private".into()),
        ..Default::default()
    };
    let selected = [first, second];
    let mixed = plan_batch(&selected, &opts).unwrap();
    assert!(mixed.options().raw_transcript.is_none());
    assert!(
        mixed
            .operations()
            .iter()
            .all(|op| preview_operation(op).len() == 1)
    );
    let single = plan_batch(&selected[..1], &opts).unwrap();
    assert_eq!(preview_operation(&single.operations()[0]).len(), 2);
}

#[test]
fn control_characters_are_cleaned_and_printable_text_survives() {
    let cases = [
        ("a\nb", "a b"),
        ("a\r\n\r\nb", "a b"),
        ("a \t b", "a b"),
        ("\nleading", "leading"),
        ("trailing\n", "trailing"),
        ("Fix \u{1b}[31mred\u{1b}[0m bug", "Fix red bug"),
        ("\u{1b}[38;5;208morange", "orange"),
        ("title\u{1b}]0;window title\u{7}rest", "titlerest"),
        ("link\u{1b}]8;;https://x\u{1b}\\text", "linktext"),
        ("bell\u{7} and del\u{7f}", "bell and del"),
        ("c1 \u{9b}31mcsi and \u{9d}0;osc\u{9c}end", "c1 csi and end"),
        ("next\u{85}line", "next line"),
        ("cursor \u{1b}OAup", "cursor up"),
        ("\u{1b}(Bcharset", "charset"),
        ("\u{1b}hello after Esc", "hello after Esc"),
        ("unterminated \u{1b}[31", "unterminated "),
        ("lone \u{1b}", "lone "),
        (
            "bidi \u{202e}reversed\u{202c} and \u{2067}isolated\u{2069}\u{200f}",
            "bidi reversed and isolated",
        ),
        ("line\u{2028}and\u{2029} paragraph", "line and paragraph"),
    ];
    for (raw, clean) in cases {
        assert_eq!(clean_task_text(raw), clean, "{raw:?}");
    }
    for printable in [
        "emoji 😀 and e\u{301} and 研究 and Büro",
        "zero\u{200d}width joiner and variation selector \u{2764}\u{fe0f} stay",
        "",
    ] {
        assert!(matches!(
            clean_task_text(printable),
            std::borrow::Cow::Borrowed(text) if text == printable
        ));
    }
    assert_eq!(
        sanitize_project("\u{1b}[32mpaper").as_deref(),
        Some("paper")
    );
    assert_eq!(
        sanitize_tag("\u{1b}[31mred\u{1b}[0m").as_deref(),
        Some("red")
    );
}

#[test]
fn exports_with_raw_control_characters_still_parse() {
    let raw = "[\n{\"id\":1,\"description\":\"Fix \u{1b}[31mred\u{7} \\\"q\\\" \\\\ \u{1}😀 e\u{301}\",\
               \"status\":\"pending\",\"uuid\":\"00000000-0000-4000-8000-000000000001\",\
               \"annotations\":[{\"entry\":\"20261222T100000Z\",\"description\":\"note\u{1b}x\"}]}\n]\n";
    let tasks: Vec<TwTask> = parse_export_json(raw).unwrap();
    assert_eq!(
        tasks[0].description,
        "Fix \u{1b}[31mred\u{7} \"q\" \\ \u{1}😀 e\u{301}"
    );
    assert_eq!(tasks[0].annotations[0].description, "note\u{1b}x");
    // Valid exports, including escaped control characters, parse as before.
    let valid = "[{\"id\":1,\"description\":\"tab\\there\",\"status\":\"pending\",\"uuid\":\"u\"}]";
    let tasks: Vec<TwTask> = parse_export_json(valid).unwrap();
    assert_eq!(tasks[0].description, "tab\there");
    assert!(parse_export_json::<Vec<TwTask>>("[{\"id\":\u{1b}}]").is_err());
}

/// FEAT-29: bugwarrior's issue links are read for display, yet still count as attributes
/// taskvoice does not own, so undo never deletes such a task as if it had only created it.
#[test]
fn issue_links_are_read_and_still_count_as_foreign_attributes() {
    let row = |extra: &str| -> ExportedTask {
        let json =
            format!("[{{\"description\":\"x\",\"status\":\"pending\",\"uuid\":\"u\"{extra}}}]");
        parse_export_json::<Vec<ExportedTask>>(&json)
            .unwrap()
            .remove(0)
    };
    assert!(!row("").has_extra_fields());
    let linked = row(",\"githuburl\":\"https://github.com/acme/repo/issues/4\"");
    assert!(linked.has_extra_fields());
    assert_eq!(linked.task.issue_links()[0].label(), "acme/repo#4");
    assert!(row(",\"jiraid\":7").has_extra_fields());
    assert!(row(",\"hookfield\":\"x\"").has_extra_fields());
    // They are never written back or printed raw.
    let json = serde_json::to_value(&linked.task).unwrap();
    assert!(json.get("githuburl").is_none(), "{json}");
}

#[cfg(unix)]
#[test]
fn failed_writes_quote_stderr_then_stdout_and_logs_get_only_the_exit_code() {
    use std::os::unix::process::ExitStatusExt;
    let output = |stdout: &str, stderr: &str| std::process::Output {
        status: std::process::ExitStatus::from_raw(4 << 8),
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
    };
    let message = |stdout, stderr| FailedExit::from_output(4, &output(stdout, stderr)).message;
    assert_eq!(message("ignored\n", " sync failed \n"), "sync failed");
    assert_eq!(
        message(
            "Created task 3fa85f64-5717-4562-b3fc-2c963f66afa6.\nTask 2 'x' already started.\n",
            ""
        ),
        "Task 2 'x' already started."
    );
    assert_eq!(message("Created task 7.\n", "  "), writes::NO_MESSAGE);

    let secret = "Call Dr. Who about the biopsy";
    let failed = FailedExit {
        code: 4,
        message: format!("hook refused '{secret}'\n\u{1b}[31msecond line"),
    };
    assert_eq!(
        failed.summary(),
        format!("exit code 4: hook refused '{secret}' second line")
    );
    assert_eq!(failed.log_summary(), "exit code 4");
    let long = FailedExit {
        code: 1,
        message: "x".repeat(500),
    };
    assert_eq!(long.summary().chars().count(), "exit code 1: ".len() + 201);

    let item = StructuredItem {
        kind: ItemKind::Todo,
        description: secret.into(),
        target: None,
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: vec![],
    };
    let errors = [
        failed.rejected(),
        failed.uncertain("the task could not be found afterwards"),
        TaskwarriorError::Signaled {
            signal: 9,
            stderr: secret.into(),
        },
        InputError::InvalidDue { raw: secret.into() }.into(),
        InputError::InvalidIdentifier { raw: secret.into() }.into(),
        InputError::InvalidFilter {
            field: "tag",
            raw: secret.into(),
        }
        .into(),
        InputError::NoOpUpdate { id: secret.into() }.into(),
        TaskwarriorError::Conflict {
            uuid: "00000000-0000-4000-8000-000000000001".into(),
            id: Some(4),
            reason: secret.into(),
        },
        TaskwarriorError::MutationUnknown {
            committed_batch: None,
            uncertain: Box::new(item.clone()),
            remaining: vec![item.clone()],
            history_warning: Some(secret.into()),
            reason: secret.into(),
        },
        TaskwarriorError::PartialBatch {
            committed_batch: Box::new(empty_batch("b")),
            remaining: vec![item],
            history_warning: Some(secret.into()),
            reason: secret.into(),
        },
        TaskwarriorError::ParseExport(
            serde_json::from_str::<Vec<TwTask>>(&format!(
                "[{{\"description\": 1, \"x\": \"{secret}\""
            ))
            .unwrap_err(),
        ),
    ];
    for err in errors {
        let log = err.log_summary();
        assert!(!log.contains("Dr. Who") && !log.contains("biopsy"), "{log}");
        assert!(!log.contains("Some(") && !log.contains("None"), "{log}");
    }
    assert_eq!(
        failed.rejected().log_summary(),
        "taskwarrior command failed (exit code 4)"
    );
    assert_eq!(
        failed.rejected().to_string(),
        format!(
            "taskwarrior command failed (exit code 4): hook refused '{secret}'\n\u{1b}[31msecond line"
        )
    );
    let unknown = TaskwarriorError::CommandFailed {
        code: None,
        stderr: String::new(),
    };
    assert!(!unknown.to_string().contains("None"), "{unknown}");
}

/// Value errors moved to `domain::InputError`; wrapped in `TaskwarriorError` they read exactly as
/// before, and so do the bare ones planning returns.
#[test]
fn rejected_values_read_as_before() {
    let cases = [
        (
            InputError::InvalidDue { raw: "soon".into() },
            "invalid due/wait date `soon`: expected YYYY-MM-DD or YYYY-MM-DDTHH:MM:SS",
        ),
        (
            InputError::InvalidIdentifier { raw: "0".into() },
            "invalid task identifier `0`: expected a positive task ID or UUID",
        ),
        (
            InputError::InvalidFilter {
                field: "tag",
                raw: "+".into(),
            },
            "invalid filter `tag` value `+`",
        ),
        (
            InputError::NoOpUpdate { id: "7".into() },
            "no update fields supplied for task `7`",
        ),
        (
            InputError::EmptyDescription,
            "a todo or finding needs a non-empty description",
        ),
        (
            InputError::InvalidText,
            "task descriptions and annotations cannot contain a NUL character",
        ),
    ];
    for (error, message) in cases {
        assert_eq!(error.to_string(), message);
        let summary = error.log_summary();
        let wrapped = TaskwarriorError::from(error);
        assert_eq!(wrapped.to_string(), message);
        assert_eq!(wrapped.log_summary(), summary);
    }
}

/// An update item clears a field with an empty or blank string (its durable wire format, also
/// used by editor drafts and saved captures). Planning turns that into `PatchField::Clear`, the
/// same operation a `TaskUpdate` asking for a clear plans to, and Review gets `""` back.
#[test]
fn an_empty_string_in_an_update_item_plans_to_a_clear() {
    let item = StructuredItem {
        kind: ItemKind::Update,
        description: String::new(),
        target: Some("7".into()),
        project: Some(String::new()),
        due: Some(String::new()),
        wait: Some(" ".into()),
        priority: Some(Priority::L),
        tags: vec![],
    };
    let opts = CommitOptions::default();
    let plan = plan_batch(std::slice::from_ref(&item), &opts).unwrap();
    let crate::domain::Operation::Update { patch, note, .. } = &plan.operations()[0] else {
        panic!("{:?}", plan.operations());
    };
    assert_eq!(patch.project, PatchField::Clear);
    assert_eq!(patch.due, PatchField::Clear);
    assert_eq!(patch.wait, PatchField::Clear);
    assert_eq!(patch.priority, PatchField::Set(Priority::L));
    assert_eq!(*note, None);
    let planned = &plan.items()[0];
    assert_eq!(
        (
            planned.project.as_deref(),
            planned.due.as_deref(),
            planned.wait.as_deref()
        ),
        (Some(""), Some(""), Some(""))
    );

    let direct = DirectChange::Update(TaskUpdate {
        patch: TaskPatch {
            project: PatchField::Clear,
            due: PatchField::Clear,
            wait: PatchField::Clear,
            priority: PatchField::Set(Priority::L),
            ..TaskPatch::default()
        },
        note: None,
    });
    assert_eq!(
        crate::planning::plan_direct("7", &direct, &opts).unwrap(),
        plan.operations()[0]
    );
}
