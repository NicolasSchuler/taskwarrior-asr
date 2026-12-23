use std::time::Duration;

use chrono::{DateTime, Local, TimeZone};

use super::answer::*;
use super::capture::*;
use super::hints::*;
use super::lists::*;
use super::review::*;
use super::text::*;
use super::*;
use crate::domain::{
    CommitOptions, CommittedKind, ItemKind, Priority, StructuredItem, TwAnnotation, TwTask,
};
use crate::history::{CommittedItem, PriorTaskState};
use crate::text::search::SearchQuery;
use crate::text::strip_ansi;
use crate::ui::renderer::SelectionFrame;
use crate::ui::style;
use crate::ui::waveform::WaveformMeter;

#[test]
fn typed_input_header_shows_only_the_stages_that_happen() {
    let typed = render_structuring_frame(
        Progress {
            tick: 0,
            model: "m",
            elapsed: Duration::ZERO,
        },
        "fix bug",
        None,
        CaptureInput::Text,
        RenderEnv::plain(80),
    );
    assert_eq!(typed[0], "● Sort ▸ Review");
    let spoken = render_structuring_frame(
        Progress {
            tick: 0,
            model: "m",
            elapsed: Duration::ZERO,
        },
        "fix bug",
        None,
        CaptureInput::Microphone,
        RenderEnv::plain(80),
    );
    assert_eq!(spoken[0], "✓ Record ▸ ✓ Transcribe ▸ ● Sort ▸ Review");
    // An audio file is not a recording.
    let from_file = render_structuring_frame(
        Progress {
            tick: 0,
            model: "m",
            elapsed: Duration::ZERO,
        },
        "fix bug",
        None,
        CaptureInput::File,
        RenderEnv::plain(80),
    );
    assert_eq!(from_file[0], "✓ File ▸ ✓ Transcribe ▸ ● Sort ▸ Review");

    let mut state = ReviewViewState::new(false, false);
    state.input = CaptureInput::File;
    let review = render_review_frame(
        Some("fix bug"),
        &[],
        &CommitOptions::default(),
        None,
        &state,
        None,
        RenderEnv::plain(160),
    );
    assert_eq!(review[0], "✓ File ▸ ✓ Transcribe ▸ ✓ Sort ▸ ● Review");
    state.header = Some("● MEETING ▸ Review".into());
    let review = render_review_frame(
        Some("fix bug"),
        &[],
        &CommitOptions::default(),
        None,
        &state,
        None,
        RenderEnv::plain(160),
    );
    assert_eq!(review[0], "● MEETING ▸ Review");
    state.header = None;
    state.input = CaptureInput::Text;
    let review = render_review_frame(
        Some("fix bug"),
        &[],
        &CommitOptions::default(),
        None,
        &state,
        None,
        RenderEnv::plain(160),
    );
    assert_eq!(review[0], "✓ Sort ▸ ● Review");
}

/// The stepper gives up one piece at a time as the terminal narrows, and the active
/// stage always stays.
#[test]
fn headers_shrink_one_step_at_a_time_to_the_width() {
    let header = |stage, width| {
        render_header(
            stage,
            Some("taskvoice"),
            CaptureInput::Microphone,
            RenderEnv::plain(width),
        )
    };
    let structuring = [
        (55, "✓ Record ▸ ✓ Transcribe ▸ ● Sort ▸ Review  [taskvoice]"),
        (53, "✓ ▸ ✓ ▸ ● Sort ▸ Review  [taskvoice]"),
        (35, "✓ ▸ ✓ ▸ ● Sort  [taskvoice]"),
        (26, "✓ ▸ ● Sort  [taskvoice]"),
        (22, "● Sort  [taskvoice]"),
        (18, "● Sort  [taskvoi…]"),
        (15, "● Sort  [task…]"),
        (13, "● Sort"),
    ];
    for (width, expected) in structuring {
        assert_eq!(
            header(PipelineStage::Structuring, width),
            expected,
            "{width}"
        );
    }
    assert_eq!(
        header(PipelineStage::Review, 30),
        "✓ ▸ ✓ ▸ ● Review  [taskvoice]"
    );

    for stage in [
        PipelineStage::Transcribing,
        PipelineStage::Structuring,
        PipelineStage::Review,
    ] {
        let mut previous = 0;
        for width in 20..=80 {
            for color in [false, true] {
                let env = RenderEnv {
                    color,
                    ..RenderEnv::plain(width)
                };
                let line = render_header(stage, Some("taskvoice"), CaptureInput::File, env);
                assert!(
                    display_width(&line) <= width,
                    "{stage:?} at {width}: {line:?}"
                );
            }
            // A wider terminal never shows less.
            let shown = display_width(&header(stage, width));
            assert!(shown >= previous, "{stage:?} at {width}");
            previous = shown;
        }
    }
}

/// While the microphone records, the first row says only that, and where the tasks go.
#[test]
fn the_recording_header_names_only_the_recording() {
    let header = |paused, width| {
        render_recording_header(
            "Recording",
            Some("taskvoice"),
            paused,
            RenderEnv::plain(width),
        )
    };
    assert_eq!(header(false, 80), "● Recording  [taskvoice]");
    assert_eq!(header(true, 80), "❚❚ Paused  [taskvoice]");
    for width in 20..=40 {
        assert!(display_width(&header(false, width)) <= width, "{width}");
    }
}

/// The steps of a spoken question: it is answered, not sorted into tasks and reviewed.
#[test]
fn a_question_has_its_own_steps() {
    let header = |stage| render_header(stage, None, CaptureInput::Question, RenderEnv::plain(80));
    assert_eq!(header(PipelineStage::Transcribing), "● Transcribe ▸ Answer");
    assert_eq!(
        header(PipelineStage::Structuring),
        "✓ Transcribe ▸ ● Answer"
    );
}

/// Every row of the recording, transcribing, structuring and `ask` frames apart from the
/// key hints (which fit from 30 columns) fits the terminal from 20 columns, with or without
/// colour, and the waveform leaves the timer its room.
#[test]
fn capture_progress_rows_fit_narrow_terminals() {
    for width in [20, 30, 40, 50, 80, 120] {
        for color in [false, true] {
            let env = RenderEnv {
                color,
                ..RenderEnv::plain(width)
            };
            let meter = WaveformMeter::new(responsive_waveform_width(width));
            let progress = Progress {
                tick: 3,
                model: "whisper-large-v3-turbo-with-a-long-name",
                elapsed: Duration::from_millis(1234),
            };
            let recording = render_recording_frame(
                &meter,
                &RecordingStatus {
                    elapsed: Duration::from_secs(75),
                    paused: false,
                    microphone: "MacBook Pro Microphone",
                    stream_warning: Some("the input device went away"),
                    confirm_discard: false,
                    stopping_in_secs: None,
                    then: AfterRecording::Review,
                },
                Some("taskvoice"),
                env,
            );
            let mut rows = recording[..3].to_vec();
            rows.extend(render_transcribing_frame(
                progress,
                Some("taskvoice"),
                CaptureInput::Microphone,
                env,
            ));
            let structuring = render_structuring_frame(
                progress,
                "fix it",
                Some("taskvoice"),
                CaptureInput::Microphone,
                env,
            );
            rows.extend(structuring);
            rows.extend(render_thinking_frame(
                progress,
                Some("what did I decide about the baselines last week?"),
                "paper",
                env,
            ));
            for row in &rows {
                assert!(display_width(row) <= width, "{width}: {row:?}");
            }
            let wave = strip_ansi(&rows[1]);
            assert!(wave.contains("01:15.0"), "{width}: {wave:?}");
            // The microphone error has a row of its own, below the waveform.
            assert!(!wave.contains("mic"), "{width}: {wave:?}");
            let mic = strip_ansi(&rows[2]);
            assert!(mic.starts_with("  ⚠ mic: the"), "{width}: {mic:?}");
            assert_eq!(
                mic.contains("the input device went away"),
                width >= 40,
                "{width}: {mic:?}"
            );
        }
    }
    let wide = render_transcribing_frame(
        Progress {
            tick: 0,
            model: "whisper-large-v3",
            elapsed: Duration::from_millis(400),
        },
        None,
        CaptureInput::File,
        RenderEnv::plain(80),
    );
    assert_eq!(wide[1], "  · Transcribing · whisper-large-v3 · 0.4s");
    let narrow = render_transcribing_frame(
        Progress {
            tick: 0,
            model: "whisper-large-v3",
            elapsed: Duration::from_millis(400),
        },
        None,
        CaptureInput::File,
        RenderEnv::plain(30),
    );
    assert_eq!(narrow[1], "  · Transcribing · 0.4s");
}

const LONG_TASK: &str = "Write the related work section for the workshop paper draft";

/// A long Review card wraps beneath its own text, every row of every view fits from 30
/// columns, and the transcript above the cards takes at most two rows.
#[test]
fn long_review_cards_wrap_under_their_own_text() {
    let mut item = todo(LONG_TASK);
    item.project = Some("paper".into());
    item.priority = Some(Priority::H);
    item.tags = vec!["writing".into()];
    let mut note = todo("Asked the reviewers about the camera ready deadline for the workshop");
    note.kind = ItemKind::Annotate;
    note.target = Some("12".into());
    let items = [item, note];
    let mut views = cards(&items);
    views[0].hint = Some("Looks like #7 Write the related work section for the workshop");
    let mut state = ReviewViewState::new(true, true);
    state.show_raw_commands = true;
    let transcript = "add a task to write the related work section for the workshop paper \
                      draft and note on twelve that I asked the reviewers about the deadline";

    let frame = render_review_frame(
        Some(transcript),
        &views,
        &CommitOptions::default(),
        None,
        &state,
        None,
        RenderEnv::plain(50),
    );
    let title = frame
        .iter()
        .position(|l| l.starts_with("▸ + TASK"))
        .unwrap();
    assert_eq!(
        frame[title..title + 3],
        [
            "▸ + TASK     Write the related work section for",
            "             the workshop paper draft",
            "             proj:paper  P:H  #writing",
        ]
    );
    assert_eq!(
        frame[title + 3..title + 5],
        [
            "             ↳ Looks like #7 Write the related",
            "               work section for the workshop",
        ]
    );
    // The transcript wraps beneath its opening quote and stops after two rows.
    assert_eq!(
        frame[1..3],
        [
            "  “add a task to write the related work section",
            "   for the workshop paper draft and note on twelv…",
        ]
    );

    for width in [30, 50, 80, 120] {
        for color in [false, true] {
            let env = RenderEnv {
                color,
                ..RenderEnv::plain(width)
            };
            let frame = render_review_frame(
                Some(transcript),
                &views,
                &CommitOptions::default(),
                Some("taskvoice"),
                &state,
                None,
                env,
            );
            for row in &frame {
                assert!(display_width(row) <= width, "{width}: {row:?}");
            }
            // Every row of a card after its title starts under the card's text.
            let plain_rows: Vec<String> = frame.iter().map(|r| strip_ansi(r)).collect();
            let first = plain_rows
                .iter()
                .position(|l| l.starts_with("▸ + TASK"))
                .unwrap();
            assert!(
                plain_rows[first + 1].starts_with(&" ".repeat(13)),
                "{width}: {plain_rows:?}"
            );
        }
    }
}

/// A Today row stays on one line and gives up the end of its title; a Triage card and a receipt
/// wrap beneath their own text. The printed Today list and a receipt written to a pipe keep one
/// row per task.
#[test]
fn long_titles_are_cut_or_wrapped_in_the_terminal_and_stay_whole_when_printed() {
    let mut task = stale_task(3);
    task.description = LONG_TASK.into();
    task.priority = Some("H".into());
    task.tags = vec!["writing".into()];
    let tasks = vec![task, stale_task(4)];
    let view = today_view(&tasks, 0);
    let today = render_today_selection(&view, RenderEnv::plain(50)).lines;
    // Without colour the selection is marked with `>`.
    let row = today.iter().position(|l| l.starts_with('>')).unwrap();
    assert_eq!(
        today[row..row + 2],
        [
            ">  #3  Write the related work section for the …  H",
            "   #4  Task number 4",
        ]
    );
    let printed = render_today_list(&tasks, 0, "paper", false, RenderEnv::plain(50));
    assert!(
        printed.contains(
            &"    #3   Write the related work section for the workshop paper draft  P:H  #writing"
                .to_string()
        ),
        "{printed:?}"
    );

    let triage = render_triage_frame(&triage_view(&tasks, 0, None), RenderEnv::plain(50));
    let row = triage.iter().position(|l| l.starts_with("  #3")).unwrap();
    assert_eq!(
        triage[row..row + 3],
        [
            "  #3  Write the related work section for the",
            "      workshop paper draft",
            "      priority H  #writing",
        ]
    );

    let committed = [CommittedItem {
        kind: CommittedKind::Todo,
        id: Some(42),
        uuid: None,
        description: LONG_TASK.into(),
        project: Some("paper".into()),
        due: None,
        wait: None,
        priority: Some(Priority::H),
        tags: vec![],
        annotation: None,
        warning: None,
        prior_state: None,
        undo: None,
    }];
    let receipt = render_permanent_receipt(&committed, "finding", false, RenderEnv::plain(50));
    assert_eq!(
        receipt.lines().take(2).collect::<Vec<_>>(),
        [
            "✓ #42  Write the related work section for the",
            "       workshop paper draft  proj:paper  P:H",
        ]
    );
    let piped = RenderEnv {
        width: usize::MAX,
        ..RenderEnv::plain(50)
    };
    assert_eq!(
        render_permanent_receipt(&committed, "finding", false, piped)
            .lines()
            .next(),
        Some("✓ #42  Write the related work section for the workshop paper draft  proj:paper  P:H")
    );

    for width in [30, 50, 80, 120] {
        for color in [false, true] {
            let env = RenderEnv {
                color,
                ..RenderEnv::plain(width)
            };
            let mut rows = render_today_selection(&view, env).lines;
            rows.extend(render_triage_frame(&triage_view(&tasks, 0, None), env));
            rows.extend(
                render_permanent_receipt(&committed, "finding", false, env)
                    .lines()
                    .map(str::to_string),
            );
            for row in &rows {
                assert!(display_width(row) <= width, "{width}: {row:?}");
            }
        }
    }
}

#[test]
fn flow_keeps_pills_whole_and_starts_after_a_lead_that_leaves_no_room() {
    let runs = [
        Run::words("alpha beta", plain).gap(0),
        Run::pill("proj:paper", plain),
    ];
    assert_eq!(
        flow("> ", &runs, 2, 14, false),
        ["> alpha beta", "  proj:paper"]
    );
    // A lead as wide as the row puts the text on the next one.
    assert_eq!(
        flow("0123456789 ", &runs, 2, 12, false),
        ["0123456789 ", "  alpha beta", "  proj:paper"]
    );
    // A pill longer than a row is cut; a word longer than a row is split.
    assert_eq!(
        flow(
            "",
            &[Run::pill("proj:a-very-long-name", plain)],
            0,
            10,
            false
        ),
        ["proj:a-ve…"]
    );
    assert_eq!(
        flow("", &[Run::words("abcdefghijkl", plain)], 0, 5, false),
        ["abcde", "fghij", "kl"]
    );
    assert_eq!(flow("lead", &[], 2, 10, false), ["lead"]);
}

/// Review names the resolved day, so a capture retried days later shows which date
/// "tomorrow" became.
#[test]
fn review_cards_name_the_day_even_for_today_and_tomorrow() {
    let items = vec![StructuredItem {
        kind: ItemKind::Todo,
        description: "Submit the camera-ready".into(),
        target: None,
        project: None,
        due: Some("2026-12-07T23:59:59".into()),
        wait: Some("2026-12-06T09:00:00".into()),
        priority: None,
        tags: vec![],
    }];
    let now = chrono::TimeZone::with_ymd_and_hms(&Local, 2026, 12, 6, 10, 0, 0)
        .single()
        .unwrap();
    let state = ReviewViewState::new(false, false);
    let frame = render_review_frame(
        None,
        &cards(&items),
        &CommitOptions::default(),
        None,
        &state,
        None,
        RenderEnv {
            now,
            width: 160,
            color: false,
            animations: false,
        },
    )
    .join("\n");
    assert!(frame.contains("due:Mon Dec 07 · tomorrow"), "{frame}");
    assert!(frame.contains("wait:Sun Dec 06 09:00 · today"), "{frame}");
}

/// The FINDING badge already says what the finding tag would: its pill is left out there, and
/// only there.
#[test]
fn the_finding_badge_replaces_the_finding_tag_pill() {
    let finding = StructuredItem {
        tags: vec!["training".into(), "finding".into()],
        ..todo("lr=3e-4 diverged")
    };
    let finding = StructuredItem {
        kind: ItemKind::Finding,
        ..finding
    };
    let tagged_todo = StructuredItem {
        tags: vec!["finding".into()],
        ..todo("Write up the divergence")
    };
    let opts = CommitOptions {
        finding_tag: "finding".into(),
        default_tags: vec!["finding".into()],
        ..CommitOptions::default()
    };
    let items = [finding, tagged_todo];
    let frame = render_review_frame(
        None,
        &cards(&items),
        &opts,
        None,
        &ReviewViewState::new(false, false),
        None,
        RenderEnv::plain(120),
    );
    let pills_after = |title: &str| {
        let at = frame.iter().position(|l| l.contains(title)).unwrap();
        frame[at + 1].clone()
    };
    let finding_pills = pills_after("lr=3e-4 diverged");
    assert!(finding_pills.contains("#training"), "{frame:#?}");
    assert!(!finding_pills.contains("#finding"), "{frame:#?}");
    assert!(
        pills_after("Write up the divergence").contains("#finding"),
        "{frame:#?}"
    );
}

#[test]
fn review_frame_renders_badges_pills_hints_global_and_command_drawer() {
    let items = vec![
        StructuredItem {
            kind: ItemKind::Todo,
            description: "Benchmark RoPE".into(),
            target: None,
            project: None,
            due: Some("2026-12-11T23:59:59".into()),
            wait: Some("2026-12-08T09:00:00".into()),
            priority: Some(Priority::H),
            tags: vec!["perf".into()],
        },
        StructuredItem {
            kind: ItemKind::Finding,
            description: "lr=3e-4 diverged".into(),
            target: None,
            project: Some(String::new()),
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        },
        StructuredItem {
            kind: ItemKind::Complete,
            description: "Send rebuttal".into(),
            target: Some("42".into()),
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        },
    ];
    let opts = CommitOptions {
        default_project: Some("my-paper".into()),
        default_tags: vec![],
        default_due_time: "23:59:59".into(),
        finding_tag: "finding".into(),
        raw_transcript: Some("benchmark rope and lr diverged".into()),
        source_annotation: None,
        git_ref: Some("main@abc1234".into()),
        code_refs: Vec::new(),
        extra_tag: None,
    };

    let mut state = ReviewViewState::new(false, true);
    let mut card_views = cards(&items);
    card_views[0].hint = Some("similar to #11 \"Benchmark RoPE kernels\"");

    let plain_closed = render_review_frame(
        Some("benchmark rope and lr diverged"),
        &card_views,
        &opts,
        Some("my-paper"),
        &state,
        None,
        RenderEnv::plain(160),
    )
    .join("\n");
    assert!(plain_closed.contains("+ TASK"));
    assert!(plain_closed.contains("◆ FINDING"));
    assert!(plain_closed.contains("✓ DONE"));
    assert!(plain_closed.contains("#42 Send rebuttal"));
    // The header names the repository's project; a card only one that differs.
    assert_eq!(plain_closed.matches("my-paper").count(), 1);
    assert!(plain_closed.contains("no project"));
    assert!(plain_closed.contains("wait:"));
    assert!(plain_closed.contains("P:H"));
    assert!(plain_closed.contains("similar to #11"));
    assert!(plain_closed.contains("[e] edit"));
    assert!(plain_closed.contains("[?] more"));
    assert!(!plain_closed.contains("$ task add"));

    // Skip second item and open command drawer.
    state.select_next(items.len());
    card_views[state.selected].skipped = true;
    state.show_raw_commands = true;
    let plain_open = render_review_frame(
        None,
        &card_views,
        &opts,
        Some("my-paper"),
        &state,
        None,
        RenderEnv::plain(160),
    )
    .join("\n");
    assert!(plain_open.contains("$ task add project:my-paper"));
    assert!(
        plain_open
            .contains("$ task <new> annotate -- 'transcript: benchmark rope and lr diverged'")
    );
    assert!(plain_open.contains("⊘ SKIP"));
    assert!(plain_open.contains("[Enter] save 2 of 3"));
}

#[test]
fn receipt_is_compact_and_shows_ids_warnings_and_undo_hint() {
    let committed = vec![
        CommittedItem {
            kind: CommittedKind::Todo,
            id: Some(42),
            uuid: Some("11111111-1111-4111-8111-111111111111".into()),
            description: "Finish ablation table".into(),
            project: Some("my-paper".into()),
            due: Some("2026-12-11T23:59:59".into()),
            wait: None,
            priority: Some(Priority::H),
            tags: vec![],
            annotation: None,
            warning: None,
            prior_state: None,
            undo: Some(crate::history::UndoEffect::fixture()),
        },
        CommittedItem {
            kind: CommittedKind::Finding,
            id: None,
            uuid: Some("22222222-2222-4222-8222-222222222222".into()),
            description: "Cosine warmup already tested".into(),
            project: Some("my-paper".into()),
            due: None,
            wait: None,
            priority: None,
            tags: vec!["finding".into()],
            annotation: None,
            warning: Some("annotation failed".into()),
            prior_state: None,
            undo: Some(crate::history::UndoEffect::fixture()),
        },
    ];

    let receipt = render_permanent_receipt(&committed, "finding", true, RenderEnv::plain(80));
    let lines: Vec<&str> = receipt.lines().collect();
    assert_eq!(lines.len(), 5);
    assert!(lines[0].contains("✓ #42"));
    assert!(lines[1].contains("◆ logged (+finding)"));
    assert!(lines[2].contains("⚠ annotation failed"));
    assert_eq!(lines[3], "  saved word for word");
    assert_eq!(lines[4], "  undo: taskvoice undo");

    let mut unidentified = committed;
    unidentified[0].uuid = None;
    let receipt = render_permanent_receipt(&unidentified, "finding", false, RenderEnv::plain(80));
    assert!(!receipt.contains("undo") && !receipt.contains("word for word"));
    assert_eq!(
        render_permanent_receipt(&[], "finding", false, RenderEnv::plain(80)),
        ""
    );
}

/// Pills are separated by two spaces in every view; ` · ` only joins the parts of one pill
/// (`due:Fri Dec 11 · in 5d`).
#[test]
fn pills_are_separated_by_two_spaces_in_every_view() {
    let receipt = render_permanent_receipt(
        &[CommittedItem {
            kind: CommittedKind::Todo,
            id: Some(42),
            uuid: None,
            description: "Finish ablation table".into(),
            project: Some("my-paper".into()),
            due: Some("2026-12-11T23:59:59".into()),
            wait: None,
            priority: Some(Priority::H),
            tags: vec![],
            annotation: None,
            warning: None,
            prior_state: None,
            undo: None,
        }],
        "finding",
        false,
        RenderEnv::plain(120),
    );
    let first = receipt.lines().next().unwrap();
    assert!(
        first.contains("Finish ablation table  proj:my-paper  due:"),
        "{first}"
    );
    assert!(
        first.ends_with("  P:H") && !first.contains("· P:"),
        "{first}"
    );

    let mut task = stale_task(1);
    task.priority = Some("H".into());
    task.tags = vec!["a".into(), "b".into()];
    let tasks = std::slice::from_ref(&task);
    let today = render_today_list(tasks, 0, "all projects", true, RenderEnv::plain(200)).join("\n");
    assert!(
        today.contains("Task number 1  proj:paper  P:H  #a  #b"),
        "{today}"
    );

    let mut finding = stale_task(2);
    finding.tags = vec!["finding".into(), "a".into(), "b".into()];
    let table = render_findings_table(
        &[finding],
        "paper",
        "finding",
        false,
        false,
        None,
        RenderEnv::plain(200),
    );
    assert!(table.contains("Task number 2  #a  #b"), "{table}");
}

#[test]
fn markdown_answer_handles_unmatched_delimiters_safely() {
    let styled = render_markdown_answer(
        "- Formula 2 * 3 = 6 and stray `backtick plus **bold** and #42",
        "paper",
        RenderEnv {
            color: true,
            ..RenderEnv::plain(200)
        },
    );
    // Unmatched backtick must remain literal and not swallow **bold** or #42 styling.
    let stripped = strip_ansi(&styled);
    assert!(stripped.contains("Formula 2 * 3 = 6 and stray `backtick plus bold and #42"));
    assert!(styled.contains("\x1b[1;39mbold\x1b[0m"));
    assert!(styled.contains("\x1b[1;39m#42\x1b[0m"));
}

/// An edit's receipt shows each changed value as `old → new`, the old title, and only the tags
/// the task did not have.
#[test]
fn the_receipt_of_an_edit_shows_old_and_new_values() {
    let edit = CommittedItem {
        kind: CommittedKind::Update,
        id: Some(5),
        uuid: Some("55555555-5555-4555-8555-555555555555".into()),
        description: "Send the final draft".into(),
        project: Some("thesis".into()),
        due: Some("2026-12-30".into()),
        wait: None,
        priority: Some(Priority::H),
        tags: vec!["writing".into(), "urgent".into()],
        annotation: None,
        warning: None,
        prior_state: Some(PriorTaskState {
            description: "Send draft".into(),
            project: None,
            due: Some("2026-12-24T10:00:00".into()),
            wait: Some("2026-12-23".into()),
            priority: Some("H".into()),
            tags: vec!["writing".into()],
            was_active: false,
        }),
        undo: None,
    };
    let env = RenderEnv {
        now: Local.with_ymd_and_hms(2026, 12, 23, 9, 0, 0).unwrap(),
        ..RenderEnv::plain(usize::MAX)
    };
    let receipt = |item: &CommittedItem| {
        render_permanent_receipt(std::slice::from_ref(item), "f", false, env)
    };
    assert_eq!(
        receipt(&edit),
        "✎ updated #5  Send the final draft  was: Send draft  no project → proj:thesis  \
         due:Thu Dec 24 10:00 → Wed Dec 30 · in 7d  #urgent"
    );
    // A cleared date, and nothing about what the edit left alone.
    let cleared = CommittedItem {
        description: "Send draft".into(),
        project: None,
        due: Some(String::new()),
        priority: None,
        tags: Vec::new(),
        ..edit
    };
    assert_eq!(
        receipt(&cleared),
        "✎ updated #5  Send draft  due:Thu Dec 24 10:00 → none"
    );
}

/// The receipt of a new task or finding names its tags; the finding tag is in its mark already.
#[test]
fn a_receipt_names_the_tags_that_were_set() {
    let item = |kind, tags: &[&str]| CommittedItem {
        kind,
        id: Some(1),
        uuid: None,
        description: "Seed 7 diverges".into(),
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: tags.iter().map(|tag| (*tag).into()).collect(),
        annotation: None,
        warning: None,
        prior_state: None,
        undo: None,
    };
    let items = [
        item(CommittedKind::Todo, &["writing"]),
        item(CommittedKind::Finding, &["finding", "exp"]),
    ];
    assert_eq!(
        render_permanent_receipt(&items, "finding", false, RenderEnv::plain(80)),
        "✓ #1  Seed 7 diverges  #writing\n◆ logged (+finding)  Seed 7 diverges  #exp"
    );
}

#[test]
fn findings_table_today_triage_and_digest_views_render_cleanly() {
    assert_eq!(
        render_findings_table(
            &[],
            "my-repo",
            "note",
            false,
            false,
            None,
            RenderEnv::plain(200)
        ),
        "No findings in my-repo. Say or type what you learned, or log one with `taskvoice note \"…\"`."
    );

    let sample = vec![TwTask {
        id: Some(7),
        uuid: "11111111-1111-4111-8111-111111111111".into(),
        description: "AdamW lr=1e-2 diverged".into(),
        status: "completed".into(),
        project: Some("paper".into()),
        due: None,
        wait: None,
        scheduled: None,
        start: None,
        entry: Some("20261206T080000Z".into()),
        end: Some("20261206T080000Z".into()),
        modified: None,
        priority: Some("H".into()),
        tags: vec!["finding".into(), "opt".into()],
        annotations: vec![TwAnnotation {
            entry: None,
            description: "git: main@abc1234".into(),
        }],
        depends: vec![],
        urgency: Some(5.0),
        ..Default::default()
    }];
    let table = render_findings_table(
        &sample,
        "all projects",
        "finding",
        true,
        true,
        None,
        RenderEnv::plain(200),
    );
    assert!(table.contains("◆ Findings (+finding) [all projects] · 1 entry"));
    assert!(table.contains("AdamW lr=1e-2 diverged"));
    assert!(table.contains("#opt"));
    assert!(table.contains("git: main@abc1234"));

    // Matches are bold and underlined only with colour, and the annotation keeps its style
    // after a highlighted word.
    let query = SearchQuery::parse("lr=1e-2 main").unwrap();
    let plain = render_findings_table(
        &sample,
        "p",
        "finding",
        false,
        true,
        Some(&query),
        RenderEnv::plain(200),
    );
    assert!(!plain.contains('\x1b'), "{plain:?}");
    assert!(plain.contains("AdamW lr=1e-2 diverged"));
    let colored = RenderEnv {
        color: true,
        ..RenderEnv::plain(200)
    };
    let styled = render_findings_table(&sample, "p", "finding", false, true, Some(&query), colored);
    let mark = |s: &str| style::paint(true, "1;4", s);
    assert!(
        styled.contains(&format!("AdamW {} diverged", mark("lr=1e-2"))),
        "{styled:?}"
    );
    let annotation = [
        style::cyan(true, "    ↳ git: "),
        style::cyan(true, &mark("main")),
        style::cyan(true, "@abc1234"),
    ]
    .concat();
    assert!(styled.contains(&annotation), "{styled:?}");
    assert_eq!(strip_ansi(&styled), plain);

    // A long finding wraps under its own text, and stays on one line in a pipe.
    let mut long = sample[0].clone();
    long.description = "Rank 16 matches full fine-tuning  on the validation split \
                        within two tenths of a point"
        .into();
    long.annotations[0].description = "The run with the larger batch diverged after two \
                                       thousand steps, twice"
        .into();
    let table = |width, project| {
        let env = RenderEnv::plain(width);
        render_findings_table(&[long.clone()], "p", "finding", project, true, None, env)
    };
    assert_eq!(
        table(60, false),
        "◆ Findings (+finding) [p] · 1 entry\n\n\
         \x20 2026-12-06  Rank 16 matches full fine-tuning on the\n\
         \x20             validation split within two tenths of a point\n\
         \x20             #opt\n\
         \x20   ↳ The run with the larger batch diverged after two\n\
         \x20     thousand steps, twice"
    );
    for width in [30, 44, 80] {
        for row in table(width, true).lines().skip(1) {
            assert!(display_width(row) <= width, "{row:?} at {width}");
        }
    }
    let whole = table(usize::MAX, true);
    assert!(
        whole.contains(&format!("{}  #opt\n", long.description)),
        "{whole}"
    );
    assert_eq!(whole.lines().count(), 4, "{whole}");

    let view = TodayView {
        waiting_count: 2,
        ..today_view(&sample, 0)
    };
    let today = render_today_selection(&view, RenderEnv::plain(160)).lines;
    assert_eq!(today[0], "◆ Today  [paper] · 1 open · 2 waiting");
    assert!(today.join("\n").contains("#7"));

    let triage =
        render_triage_frame(&triage_view(&sample, 0, None), RenderEnv::plain(160)).join("\n");
    assert!(
        triage.starts_with("◆ Triage  [paper] · 1 of 1\n"),
        "{triage}"
    );

    let digest = render_digest_markdown(&DigestReport {
        completed: &sample,
        findings: &sample,
        active_count: 1,
        ready_count: 3,
        stale_count: 1,
        scope: "paper",
        since_days: 7,
        finding_tag: "finding",
        summary: Some("Good progress on ablation runs."),
    });
    assert!(digest.contains("# Digest — paper (last 7d)"));
    assert!(digest.contains("Good progress on ablation runs."));
    assert!(digest.contains("git: main@abc1234"));
}

#[test]
fn today_plain_renders_15_rows_review_resets_skip_and_digest_sanitizes_summary() {
    let tasks: Vec<TwTask> = (1..=15)
        .map(|n| TwTask {
            id: Some(n),
            uuid: format!("{n:08}-1111-4111-8111-111111111111"),
            description: format!("Task number {n}"),
            status: "pending".into(),
            project: Some("paper".into()),
            due: None,
            wait: None,
            scheduled: None,
            start: None,
            entry: None,
            end: None,
            modified: None,
            priority: None,
            tags: vec![],
            annotations: vec![],
            depends: vec![],
            urgency: Some(1.0),
            ..Default::default()
        })
        .collect();

    // The printed list has no window: it shows every task.
    let plain = render_today_list(&tasks, 1, "paper", false, RenderEnv::plain(80)).join("\n");
    for n in 1..=15 {
        assert!(
            plain.contains(&format!("Task number {n}")),
            "missing task {n} in plain today frame"
        );
    }

    // After an edit the cards are dealt again; the selection stays on one of them.
    let mut rv = ReviewViewState::new(false, false);
    rv.selected = 2;
    rv.clamp_selection(2);
    assert_eq!(rv.selected, 1);

    // `render_digest_markdown` strips ANSI control escapes from LLM summary while keeping newlines.
    let digest = render_digest_markdown(&DigestReport {
        completed: &[],
        findings: &[],
        active_count: 0,
        ready_count: 0,
        stale_count: 0,
        scope: "paper",
        since_days: 7,
        finding_tag: "finding",
        summary: Some("- \x1b[31mRed bullet\x1b[0m\n- Second bullet"),
    });
    assert!(!digest.contains('\x1b'));
    assert!(digest.contains("- Red bullet\n- Second bullet"));
}

/// Triage in the `paper` project showing `tasks[index]`.
fn triage_view<'a>(
    tasks: &'a [TwTask],
    index: usize,
    status: Option<&'a StatusMessage>,
) -> TriageView<'a> {
    TriageView {
        tasks,
        index,
        scope: "paper",
        status,
        footer: Footer::Keys,
    }
}

/// Today in the `paper` project with `tasks[selected]` selected, in a terminal of 24 rows.
fn today_view(tasks: &[TwTask], selected: usize) -> TodayView<'_> {
    TodayView {
        tasks,
        scope: "paper",
        selected,
        rows: 24,
        ..TodayView::default()
    }
}

fn stale_task(n: u64) -> TwTask {
    TwTask {
        id: Some(n),
        uuid: format!("{n:08}-1111-4111-8111-111111111111"),
        description: format!("Task number {n}"),
        status: "pending".into(),
        project: Some("paper".into()),
        due: None,
        wait: None,
        scheduled: None,
        start: None,
        entry: None,
        end: None,
        modified: None,
        priority: None,
        tags: vec![],
        annotations: vec![],
        depends: vec![],
        urgency: Some(1.0),
        ..Default::default()
    }
}

/// A fresh Review card for each item.
fn cards(items: &[StructuredItem]) -> Vec<CardView<'_>> {
    items.iter().map(CardView::new).collect()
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

fn measured_selection(frame: &SelectionFrame, size: (u16, u16)) -> String {
    let layout = frame.layout(size);
    let actual: usize = layout
        .lines
        .iter()
        .map(|line| crate::ui::renderer::visual_rows(line, usize::from(size.0)))
        .sum();
    assert_eq!(actual, layout.rows, "{size:?} {:?}", layout.lines);
    assert!(actual < usize::from(size.1), "{size:?} {:?}", layout.lines);
    assert!(layout.can_act);
    strip_ansi(&layout.lines.join("\n"))
}

#[test]
fn today_and_triage_keep_the_selected_task_visible_after_wrapping_and_resize() {
    let tasks: Vec<_> = (1..=16)
        .map(|i| {
            let mut task = stale_task(i);
            task.description = format!("Target {i} {}", "漢e\u{301}".repeat(30));
            task
        })
        .collect();
    for selected in [15, 14, 8, 0] {
        let frames = |width: u16| {
            let env = RenderEnv {
                color: true,
                ..RenderEnv::plain(usize::from(width))
            };
            let today = TodayView {
                show_project: true,
                footer: Footer::ConfirmDelete,
                ..today_view(&tasks, selected)
            };
            let triage = TriageView {
                footer: Footer::ConfirmDelete,
                ..triage_view(&tasks, selected, None)
            };
            (
                render_today_selection(&today, env),
                render_triage_selection(&triage, env),
            )
        };
        let badge = format!("#{} ", selected + 1);
        let names = |line: &str| line.contains(&badge) && !line.contains("Delete");
        // The frame of the old width right after a resize, and the one drawn for the new width.
        let (today, triage) = frames(80);
        for size in [(80, 24), (40, 8), (24, 6), (50, 20)] {
            let (resized_today, resized_triage) = frames(size.0);
            for list in [&today, &resized_today] {
                let list = measured_selection(list, size);
                assert!(
                    list.lines()
                        .any(|line| line.starts_with('▸') && names(line)),
                    "{list}"
                );
            }
            for card in [&triage, &resized_triage] {
                let card = measured_selection(card, size);
                assert!(card.lines().any(names), "{card}");
            }
            // The question names the task and keeps its answers in every window.
            for frame in [&resized_today, &resized_triage] {
                let frame = measured_selection(frame, size);
                let question = format!("⚠ Delete #{} T", selected + 1);
                assert!(frame.contains(&question), "{size:?} {frame}");
                assert!(frame.contains("[y] yes · [Esc]"), "{size:?} {frame}");
            }
        }
        for size in [(10, 4), (80, 2), (23, 12)] {
            assert!(!today.layout(size).can_act);
            assert!(!triage.layout(size).can_act);
        }
    }
}

#[test]
fn expanded_review_keeps_the_selected_card_and_uses_the_active_batch_for_commands() {
    let mut items: Vec<_> = (1..=7)
        .map(|i| todo(&format!("Target {i} {}", "漢".repeat(90))))
        .collect();
    items[0].project = Some("home".into());
    let opts = CommitOptions {
        default_project: Some("work".into()),
        raw_transcript: Some("synthetic capture".into()),
        ..Default::default()
    };
    let mut state = ReviewViewState::new(true, false);
    state.selected = items.len() - 1;
    state.max_visible_cards = Some(5);
    let mut skipped = vec![false; items.len()];
    let render = |skipped: &[bool], items: &[StructuredItem]| {
        let mut card_views = cards(items);
        for (card, &skip) in card_views.iter_mut().zip(skipped) {
            card.skipped = skip;
        }
        render_review_selection(
            Some("transcript"),
            &card_views,
            &opts,
            Some("repo"),
            &state,
            Some("warning"),
            RenderEnv {
                now: Local::now(),
                width: 80,
                color: true,
                animations: false,
            },
        )
    };
    let frame = render(&skipped, &items);
    assert!(
        !frame
            .lines
            .join("\n")
            .contains("transcript: synthetic capture")
    );
    for size in [(80, 24), (40, 8), (24, 6)] {
        let display = measured_selection(&frame, size);
        assert!(
            display
                .lines()
                .any(|l| l.starts_with('▸') && l.contains("Target 7")),
            "{display}"
        );
        assert!(
            display.contains("warning") && display.contains("[Enter]"),
            "{display}"
        );
    }
    // Enter saves the cards out of sight too, and every size says so.
    for size in [(80, 40), (80, 24), (40, 12), (30, 10)] {
        let display = measured_selection(&frame, size);
        assert!(display.contains("Enter saves all 7"), "{size:?}: {display}");
    }
    skipped[0] = true;
    let frame = render(&skipped, &items);
    assert!(
        frame
            .lines
            .join("\n")
            .contains("transcript: synthetic capture")
    );
    assert!(measured_selection(&frame, (80, 24)).contains("Enter saves 6 of 7"));
    items[6].project = Some("🎉".into());
    let invalid = render(&skipped, &items);
    assert!(!invalid.layout((80, 24)).can_act);
    let shown = invalid.lines.join("\n");
    assert!(shown.contains("cannot be saved yet") && !shown.contains("Enter saves"));
    assert!(!invalid.lines.join("\n").contains("[Enter] save"));
}

/// The key-hint bar of each view at `width`, with the texts that must always be in it.
fn hint_bars(width: usize) -> Vec<(&'static str, String, Vec<&'static str>)> {
    let meter = WaveformMeter::new(responsive_waveform_width(width));
    let last = |lines: Vec<String>| lines.last().cloned().unwrap();
    let mut bars = Vec::new();
    for paused in [false, true] {
        bars.push((
            "recording",
            last(render_recording_frame(
                &meter,
                &RecordingStatus {
                    elapsed: Duration::from_secs(3),
                    paused,
                    microphone: "MacBook Pro Microphone",
                    stream_warning: None,
                    confirm_discard: false,
                    stopping_in_secs: None,
                    then: AfterRecording::Review,
                },
                Some("paper"),
                RenderEnv::plain(width),
            )),
            vec!["[Enter]", "[Esc] discard"],
        ));
    }
    let items = [todo("one"), todo("two"), todo("three")];
    let state = ReviewViewState::new(true, true);
    let mut card_views = cards(&items);
    card_views[1].skipped = true;
    for (name, card_views) in [
        ("review", &card_views[..]),
        ("review single", &card_views[..1]),
    ] {
        bars.push((
            name,
            last(render_review_frame(
                None,
                card_views,
                &CommitOptions::default(),
                None,
                &state,
                None,
                RenderEnv::plain(width),
            )),
            vec!["[Enter] save", "[Esc] discard"],
        ));
    }
    let tasks: Vec<TwTask> = (1..=3).map(stale_task).collect();
    bars.push((
        "today",
        last(render_today_selection(&today_view(&tasks, 0), RenderEnv::plain(width)).lines),
        vec!["[d] done", "[q] quit", "[?]"],
    ));
    bars.push((
        "triage",
        last(render_triage_frame(
            &triage_view(&tasks, 0, None),
            RenderEnv::plain(width),
        )),
        vec!["[n] keep", "[q] quit", "[?]"],
    ));
    bars
}

#[test]
fn key_hint_bars_fit_one_row_and_keep_the_primary_action_and_cancel() {
    for width in [30, 50, 60, 80, 120] {
        for (view, bar, required) in hint_bars(width) {
            assert!(!bar.contains('\n'), "{view} at {width}: {bar:?}");
            assert!(
                display_width(&bar) <= width,
                "{view} at {width} is {} columns: {bar:?}",
                display_width(&bar)
            );
            for key in required {
                assert!(bar.contains(key), "{view} at {width} lacks {key}: {bar:?}");
            }
        }
    }
    // At 30 columns the bars keep only their essential keys, always written `[key]`.
    let narrow: Vec<String> = hint_bars(30).into_iter().map(|(_, bar, _)| bar).collect();
    assert_eq!(
        narrow,
        [
            "  [Enter] next · [Esc] discard",
            "  [Enter] next · [Esc] discard",
            "  [Enter] save · [Esc] discard",
            "  [Enter] save · [Esc] discard",
            "  [d] done · [q] quit · [?]",
            "  [n] keep · [q] quit · [?]",
        ]
    );
}

/// No bar offers more than six actions; every view with more keys names `?`, which lists them.
#[test]
fn key_bars_offer_at_most_six_actions_and_the_key_for_more() {
    for width in [80, 120, 200] {
        for (view, bar, _) in hint_bars(width) {
            let actions = bar
                .split(" · ")
                .filter(|hint| !hint.contains("[?]") && !hint.contains(MORE_KEYS))
                .count();
            assert!(actions <= 6, "{view} at {width}: {bar:?}");
            assert_eq!(
                bar.contains("[?] more"),
                view != "recording",
                "{view} at {width}: {bar:?}"
            );
        }
    }
}

#[test]
fn fit_key_hints_shortens_then_drops_the_least_important_hints_first() {
    let hints = [
        KeyHint::new("[Enter] commit", ESSENTIAL),
        KeyHint::new("[a] alpha", 2).or_short("[a] a"),
        KeyHint::new("[b] bravo", 1),
        KeyHint::new("[c] charlie", 3).or_short("[c] c"),
        KeyHint::new("[Esc] cancel", ESSENTIAL),
    ];
    let full = "  [Enter] commit · [a] alpha · [b] bravo · [c] charlie · [Esc] cancel";
    assert_eq!(fit_key_hints(&hints, 200), full);
    assert_eq!(fit_key_hints(&hints, display_width(full)), full);
    // One column less: the least important hint is shortened first.
    assert_eq!(
        fit_key_hints(&hints, display_width(full) - 1),
        "  [Enter] commit · [a] alpha · [b] bravo · [c] c · [Esc] cancel"
    );
    assert_eq!(
        fit_key_hints(&hints, 60),
        "  [Enter] commit · [a] a · [b] bravo · [c] c · [Esc] cancel"
    );
    // Then hints are dropped, least important first, and the bar says so.
    assert_eq!(
        fit_key_hints(&hints, 55),
        "  [Enter] commit · [a] a · [b] bravo · [Esc] cancel · …"
    );
    assert_eq!(
        fit_key_hints(&hints, 50),
        "  [Enter] commit · [b] bravo · [Esc] cancel · …"
    );
    assert_eq!(
        fit_key_hints(&hints, 40),
        "  [Enter] commit · [Esc] cancel · …"
    );
    // Below that the `…` goes, so the bar still fits one row; essential hints stay even when
    // they do not fit.
    assert_eq!(fit_key_hints(&hints, 33), "  [Enter] commit · [Esc] cancel");
    assert_eq!(fit_key_hints(&hints, 10), "  [Enter] commit · [Esc] cancel");

    // Essential hints with short forms switch to them together, before the `…` goes.
    let hints = [
        KeyHint::new("[Enter] commit", ESSENTIAL).or_short("Enter commit"),
        KeyHint::new("[x] skip", 1),
        KeyHint::new("[Esc/q] cancel", ESSENTIAL).or_short("Esc cancel"),
    ];
    assert_eq!(
        fit_key_hints(&hints, 40),
        "  [Enter] commit · [Esc/q] cancel · …"
    );
    assert_eq!(fit_key_hints(&hints, 35), "  Enter commit · Esc cancel · …");
    assert_eq!(fit_key_hints(&hints, 28), "  Enter commit · Esc cancel");
}

/// Quiet after speech counts down in place of the key hints, at every width, and not
/// while paused.
#[test]
fn the_silence_countdown_replaces_the_hints_and_fits_the_width() {
    let meter = WaveformMeter::new(16);
    let status = |paused| RecordingStatus {
        elapsed: Duration::from_secs(9),
        paused,
        microphone: "MacBook Pro Microphone",
        stream_warning: None,
        confirm_discard: false,
        stopping_in_secs: Some(2),
        then: AfterRecording::Review,
    };
    for width in [20, 30, 40, 60, 80, 120] {
        let frame = render_recording_frame(&meter, &status(false), None, RenderEnv::plain(width));
        let notice = frame.last().unwrap();
        assert!(notice.contains("Stopping in 2s"), "{width}: {notice}");
        assert!(
            display_width(notice) <= width.max(16),
            "{width}: {notice:?}"
        );
    }
    let wide = render_recording_frame(&meter, &status(false), None, RenderEnv::plain(120));
    assert_eq!(
        wide.last().unwrap(),
        "  Stopping in 2s · speak to keep recording · [Enter] review now"
    );
    let paused = render_recording_frame(&meter, &status(true), None, RenderEnv::plain(120));
    assert!(paused.last().unwrap().contains("[Space] resume"));
}

#[test]
fn discard_notices_replace_the_hints_and_fit_the_width() {
    let meter = WaveformMeter::new(16);
    for width in [30, 40, 60, 80, 120] {
        let recording = render_recording_frame(
            &meter,
            &RecordingStatus {
                elapsed: Duration::from_secs(30),
                paused: false,
                microphone: "MacBook Pro Microphone",
                stream_warning: None,
                confirm_discard: true,
                stopping_in_secs: None,
                then: AfterRecording::Review,
            },
            None,
            RenderEnv::plain(width),
        );
        let notice = recording.last().unwrap();
        assert!(
            notice.contains("Discard") && notice.contains("[y] yes"),
            "{notice}"
        );
        assert!(notice.contains("Esc"), "{notice}");
        assert!(display_width(notice) <= width, "{width}: {notice:?}");
        assert!(!notice.contains("[Space] pause"));

        let mut state = ReviewViewState::new(false, false);
        state.confirm_discard = true;
        let one = todo("one");
        let review = render_review_frame(
            None,
            &[CardView::new(&one)],
            &CommitOptions::default(),
            None,
            &state,
            None,
            RenderEnv::plain(width),
        );
        let notice = review.last().unwrap();
        assert!(
            notice.contains("Discard") && notice.contains("[y] yes"),
            "{notice}"
        );
        assert!(notice.contains("Esc"), "{notice}");
        assert!(display_width(notice) <= width, "{width}: {notice:?}");
        assert!(!notice.contains("[Enter] save"));
    }
    let wide = render_recording_frame(
        &meter,
        &RecordingStatus {
            elapsed: Duration::from_secs(30),
            paused: false,
            microphone: "MacBook Pro Microphone",
            stream_warning: None,
            confirm_discard: true,
            stopping_in_secs: None,
            then: AfterRecording::Review,
        },
        None,
        RenderEnv::plain(120),
    );
    assert_eq!(
        wide.last().unwrap(),
        "  ⚠ Discard this recording? [y] yes · [Esc] keep recording · [Enter] save it"
    );
}

#[test]
fn processing_names_the_key_that_stops_it_and_asks_before_losing_a_recording() {
    for width in [30, 40, 60, 80, 120] {
        assert_eq!(
            render_processing_keys(false, "discard", width, false),
            "  [Esc] discard"
        );
        let notice = render_processing_keys(true, "discard", width, false);
        assert!(
            notice.contains("Discard") && notice.contains("yes") && notice.contains("[Esc]"),
            "{notice}"
        );
        assert!(display_width(&notice) <= width, "{width}: {notice:?}");
    }
    let asked = |width| render_processing_keys(true, "discard", width, false);
    assert_eq!(
        asked(80),
        "  ⚠ Discard the recording? [y] yes · [Esc] keep it (processing continues)"
    );
    assert_eq!(
        asked(60),
        "  ⚠ Discard the recording? [y] yes · [Esc] keep it"
    );
    assert_eq!(asked(45), "  ⚠ Discard recording? [y] yes · [Esc] no");
    assert_eq!(asked(40), "  ⚠ Discard? [y] yes · [Esc] no");
    assert_eq!(asked(30), "  ⚠ Discard? [y] yes, [Esc] no");
}

/// When the model is away, the question says what happened, that the words are safe and what
/// helps, and all four answers stay readable in the narrowest window.
#[test]
fn a_failed_sorting_keeps_every_answer_in_view_at_any_width() {
    let words = UnstructuredWords {
        transcript: "remind me to send the plots to Ana before the meeting on Friday morning",
        problem: "The language model is not reachable (127.0.0.1:8080). Your words are kept.",
        details: &[
            "Start the language model on this computer. `taskvoice doctor` shows what is missing."
                .to_string(),
        ],
        can_ask_again: true,
        input: CaptureInput::Microphone,
        leaving: LeavingReview::Discards,
    };
    for width in [30, 40, 60, 80, 120] {
        let frame =
            render_unstructured_choice_frame(&words, Some("paper"), false, RenderEnv::plain(width));
        for row in &frame {
            assert!(display_width(row) <= width, "{width}: {row:?}");
        }
        let text = frame.join("\n");
        for answer in [
            "[r] try again",
            "[Enter] review as one task",
            "[s] keep in the inbox",
            "[Esc] discard",
        ] {
            assert!(text.contains(answer), "{width} lacks {answer}: {text}");
        }
        let flowing = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flowing.contains("Your words are kept."), "{width}: {text}");
        assert!(flowing.contains("taskvoice doctor"), "{width}: {text}");

        // Esc asks first: the question takes the answers' place, and nothing else moves.
        let env = RenderEnv::plain(width);
        let asked = render_unstructured_choice_frame(&words, Some("paper"), true, env);
        let question = asked.last().unwrap();
        assert!(question.contains("Discard"), "{width}: {question}");
        assert!(display_width(question) <= width, "{width}: {question}");
        assert!(frame.starts_with(&asked[..asked.len() - 1]), "{asked:#?}");
    }
}

#[test]
fn layout_follows_the_terminal_size() {
    assert_eq!(review_visible_cards(10), 2);
    assert_eq!(review_visible_cards(24), 5);
    assert_eq!(review_visible_cards(60), 17);
    assert_eq!(responsive_waveform_width(20), 4);
    assert_eq!(responsive_waveform_width(40), 22);
    assert_eq!(responsive_waveform_width(60), 42);
    assert_eq!(responsive_waveform_width(200), 48);

    // The Today view fills the terminal, but for the row the cursor rests on.
    let tasks: Vec<TwTask> = (1..=60).map(stale_task).collect();
    for rows in [10, 24, 50] {
        for status in [
            None,
            Some(&StatusMessage::information("✓ Done: Task number 0")),
        ] {
            let view = TodayView {
                status,
                rows,
                ..today_view(&tasks, 0)
            };
            let frame = render_today_selection(&view, RenderEnv::plain(80)).lines;
            assert_eq!(frame.len(), rows - 1, "{frame:#?}");
        }
    }
}

#[test]
fn status_line_severity_shows_without_colour() {
    let render = |msg: StatusMessage| render_status_line(&msg, false);
    assert_eq!(
        render(StatusMessage::information("✓ Done: Write intro")),
        "  ✓ Done: Write intro"
    );
    assert_eq!(
        render(StatusMessage::warning(
            "Done: Write intro (annotation failed)"
        )),
        "  ⚠ Done: Write intro (annotation failed)"
    );
    assert_eq!(
        render(StatusMessage::error("task exited with 1")),
        "  error: task exited with 1"
    );
    // With colour each severity has its own colour too.
    let coloured: Vec<String> = [
        StatusMessage::information("x"),
        StatusMessage::warning("x"),
        StatusMessage::error("x"),
    ]
    .into_iter()
    .map(|m| render_status_line(&m, true))
    .collect();
    assert!(coloured[0].contains("\x1b[39mx"));
    assert!(coloured[1].contains("\x1b[33m⚠\x1b[0m \x1b[39mx"));
    assert!(coloured[2].contains("\x1b[31merror:\x1b[0m \x1b[39mx"));
    // A leading glyph carries the colour of information; the sentence does not.
    assert_eq!(
        render_status_line(&StatusMessage::information("✓ completed #3"), true),
        "  \x1b[32m✓\x1b[0m \x1b[39mcompleted #3\x1b[0m"
    );
}

/// On a light background bright yellow, green and cyan are hard to read, and terminals that
/// draw bold text in the bright colours make every bold accent bright. So accents are never
/// bold, a warning or question colours only its mark, and a key-hint bar draws its keys in the
/// default foreground, bold, and what they do in the normal one: faint text is lost on many screens.
#[test]
fn accents_are_never_bold_and_sentences_keep_the_default_foreground() {
    for paint in [
        style::red,
        style::green,
        style::amber,
        style::cyan,
        style::purple,
    ] {
        let styled = paint(true, "x");
        assert!(!styled.starts_with("\x1b[1;"), "{styled:?}");
    }
    let hints = [
        KeyHint::new("[Enter] commit", ESSENTIAL),
        KeyHint::new("[x] skip", 1),
        KeyHint::new("[Esc/q] cancel", ESSENTIAL),
    ];
    assert_eq!(
        render_key_hints(&hints, 80, true),
        "  \x1b[1;39m[Enter]\x1b[0m \x1b[39mcommit\x1b[0m\x1b[2m · \x1b[0m\x1b[1;39m[x]\x1b[0m \
         \x1b[39mskip\x1b[0m\x1b[2m · \x1b[0m\x1b[1;39m[Esc/q]\x1b[0m \x1b[39mcancel\x1b[0m"
    );
    assert_eq!(
        render_key_hints(&hints, 80, false),
        fit_key_hints(&hints, 80)
    );
    assert_eq!(
        strip_ansi(&render_key_hints(&hints, 30, true)),
        fit_key_hints(&hints, 30)
    );
    assert_eq!(
        fit_notice(LeavingReview::Discards.question(), 80, true),
        "  \x1b[33m⚠\x1b[0m \x1b[1;39mDiscard this capture? [y] yes · [Esc] keep reviewing\x1b[0m"
    );
}

/// Every question fits the narrowest supported screen, and only a new capture is "discarded".
#[test]
fn leaving_review_asks_what_becomes_of_the_capture() {
    for (leaving, says) in [
        (LeavingReview::Discards, "Discard"),
        (LeavingReview::KeepsInInbox, "Leave"),
    ] {
        for width in [30, 40, 80] {
            let asked = fit_notice(leaving.question(), width, false);
            assert!(display_width(&asked) <= width, "{width}: {asked}");
            assert!(asked.contains(says), "{asked}");
        }
    }
    let at_40 = fit_notice(LeavingReview::KeepsInInbox.question(), 40, false);
    assert!(at_40.contains("inbox"), "{at_40}");
    // Leaving a meeting's Review saves no tasks, which the question says; the note stays.
    let note = LeavingReview::KeepsNote.question();
    let whole = fit_notice(note, 80, false);
    assert!(
        whole.contains("Save no tasks? The meeting note stays."),
        "{whole}"
    );
    for width in [30, 40, 80] {
        assert!(display_width(&fit_notice(note, width, false)) <= width);
    }
}

/// Messages break between words; a command in backquotes and a long path stay whole.
#[test]
fn wrap_prose_keeps_commands_and_paths_whole() {
    assert_eq!(wrap_prose("one two three", 20, 0), "one two three");
    assert_eq!(wrap_prose("one two three", 8, 0), "one two\n  three");
    assert_eq!(
        wrap_prose("run `taskvoice inbox NAME --drop` now", 20, 0),
        "run\n  `taskvoice inbox NAME --drop`\n  now"
    );
    assert_eq!(
        wrap_prose("in ~/notes/paper/ablation.md now", 12, 7),
        "in\n  ~/notes/paper/ablation.md\n  now"
    );
    // A row continues under the start of its text, past its mark; a pipe keeps one line.
    let row = |width| RenderEnv::plain(width).hanging("  ✓ ", "one two three");
    assert_eq!(row(12), "  ✓ one two\n    three");
    assert_eq!(row(usize::MAX), "  ✓ one two three");
}

#[test]
fn wrap_words_breaks_between_words_and_after_slashes() {
    assert_eq!(wrap_words("", 10), vec![String::new()]);
    assert_eq!(wrap_words("one two three", 7), vec!["one two", "three"]);
    assert_eq!(wrap_words("one  two", 20), vec!["one two"]);
    // A path wider than the line breaks after a `/`, never inside a directory name.
    assert_eq!(
        wrap_words("see /a/very/long/path/name now", 10),
        vec!["see", "/a/very/", "long/path/", "name now"]
    );
    assert_eq!(
        wrap_words("~/.config/taskvoice/config.toml", 12),
        vec!["~/.config/", "taskvoice/", "config.toml"]
    );
    // A word without a separator is still split where the line ends.
    assert_eq!(wrap_words("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
    assert_eq!(wrap_words("漢字漢字", 5), vec!["漢字", "漢字"]);
}

#[test]
fn review_cards_show_existing_task_description_instead_of_uuid_prefix() {
    let make_task = |id: Option<u64>, uuid: &str, desc: &str| TwTask {
        id,
        uuid: uuid.into(),
        description: desc.into(),
        status: "pending".into(),
        project: Some("paper".into()),
        due: None,
        wait: None,
        priority: None,
        urgency: None,
        tags: vec![],
        annotations: vec![],
        entry: None,
        modified: None,
        end: None,
        start: None,
        depends: vec![],
        scheduled: None,
        ..Default::default()
    };
    let open_tasks = [
        make_task(
            Some(3),
            "8045d1d7-aaaa-bbbb-cccc-dddddddddddd",
            "Fix the tokenizer test",
        ),
        make_task(
            None,
            "99990000-1111-2222-3333-444444444444",
            "Waiting benchmark",
        ),
    ];
    let items = vec![
        StructuredItem {
            kind: ItemKind::Complete,
            description: "Fixed on main".into(),
            target: Some("8045d1d7-aaaa-bbbb-cccc-dddddddddddd".into()),
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        },
        StructuredItem {
            kind: ItemKind::Start,
            description: String::new(),
            target: Some("8045d1d7-aaaa-bbbb-cccc-dddddddddddd".into()),
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        },
        StructuredItem {
            kind: ItemKind::Update,
            description: "Fix tokenizer UTF-8 edge case".into(),
            target: Some("3".into()),
            project: None,
            due: Some("2026-12-20".into()),
            wait: None,
            priority: None,
            tags: vec![],
        },
        StructuredItem {
            kind: ItemKind::Annotate,
            description: "Waiting on review".into(),
            target: Some("99990000-1111-2222-3333-444444444444".into()),
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        },
        StructuredItem {
            kind: ItemKind::Stop,
            description: String::new(),
            target: Some("deadbeef-0000-0000-0000-000000000000".into()),
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        },
    ];

    let state = ReviewViewState::new(false, false);
    // What application::workspace::resolve_review_targets finds for these items.
    let info = ReviewTargetInfo::of;
    let targets = [
        Some(info(&open_tasks[0])),
        Some(info(&open_tasks[0])),
        Some(info(&open_tasks[0])),
        Some(info(&open_tasks[1])),
        None,
    ];
    let mut card_views = cards(&items);
    for (card, target) in card_views.iter_mut().zip(&targets) {
        card.target = target.as_ref();
    }
    let opts = CommitOptions::default();
    let frame = render_review_frame(
        None,
        &card_views,
        &opts,
        None,
        &state,
        None,
        RenderEnv::plain(100),
    );
    let joined = frame.join("\n");

    // Resolved UUID shows #3 + existing description, with closing note below (no UUID prefix).
    assert!(
        joined.contains("✓ DONE     #3 Fix the tokenizer test"),
        "{joined}"
    );
    assert!(joined.contains("↳ note: Fixed on main"), "{joined}");
    assert!(!joined.contains("[8045d1d7]"), "{joined}");

    // A resolved Start shows #3 + existing description (not "(start active timer)").
    assert!(
        joined.contains("▶ START    #3 Fix the tokenizer test"),
        "{joined}"
    );
    assert!(!joined.contains("(start active timer)"), "{joined}");

    // Numeric-ID Update shows existing description + rename subline.
    assert!(
        joined.contains("✎ EDIT     #3 Fix the tokenizer test"),
        "{joined}"
    );
    assert!(
        joined.contains("↳ rename: Fix tokenizer UTF-8 edge case"),
        "{joined}"
    );

    // Waiting task without numeric ID still shows its description alongside [short-uuid].
    assert!(
        joined.contains("✎ NOTE     [99990000] Waiting benchmark"),
        "{joined}"
    );
    assert!(joined.contains("↳ note: Waiting on review"), "{joined}");

    // Unknown target falls back cleanly to [short-uuid] + placeholder.
    assert!(
        joined.contains("■ STOP     [deadbeef] (stop active timer)"),
        "{joined}"
    );
}

/// Enter in Today opens the selected task's details under its row: what the row leaves out, such
/// as the whole title, the exact date, the project and the tags, and every note.
#[test]
fn todays_details_show_what_the_row_of_the_selected_task_leaves_out() {
    use chrono::TimeZone;
    let now = Local
        .with_ymd_and_hms(2026, 12, 22, 18, 0, 0)
        .single()
        .unwrap();
    let utc = |h, d| {
        Local
            .with_ymd_and_hms(2026, 12, d, h, 5, 0)
            .single()
            .unwrap()
            .with_timezone(&chrono::Utc)
            .format("%Y%m%dT%H%M%SZ")
            .to_string()
    };
    let mut noted = stale_task(1);
    noted.annotations = vec![TwAnnotation {
        entry: None,
        description: "Checked with Ana".into(),
    }];
    noted.tags = ["a", "b", "c", "d"].map(String::from).to_vec();
    noted.entry = Some(utc(9, 1));
    noted.start = Some(utc(17, 22));
    let mut bare = stale_task(2);
    bare.entry = Some(utc(8, 22));
    let mut long = stale_task(3);
    long.description = format!("{LONG_TASK} and send it to everyone who asked for it");
    long.project = Some("paper.talk".into());
    long.due = Some(utc(17, 21));
    long.priority = Some("M".into());
    long.modified = Some(utc(8, 19));
    let tasks = [noted, bare, long];
    let frame = |selected| {
        let view = TodayView {
            details: true,
            ..today_view(&tasks, selected)
        };
        let env = RenderEnv {
            now,
            ..RenderEnv::plain(80)
        };
        render_today_selection(&view, env).lines
    };
    let first = frame(0);
    let row = first
        .iter()
        .position(|l| l.contains("Task number 1"))
        .unwrap();
    assert_eq!(
        first[row + 1..row + 3],
        [
            "       active since 17:05 · added Tue Dec 1  #a  #b  #c  #d",
            "       ↳ Checked with Ana",
        ],
        "{first:#?}"
    );
    let second = frame(1);
    let row = second
        .iter()
        .position(|l| l.contains("Task number 2"))
        .unwrap();
    assert_eq!(second[row + 1], "       added today");
    // Only the selected task shows its details.
    assert!(!second.iter().any(|l| l.contains("Checked with Ana")));
    let third = frame(2);
    let row = third.iter().position(|l| l.starts_with('>')).unwrap();
    assert_eq!(
        third[row..row + 5],
        [
            ">  #3  Write the related work section for the workshop paper dra…  yesterday   M",
            "       Write the related work section for the workshop paper draft and send it",
            "       to everyone who asked for it",
            "       overdue since Mon Dec 21 17:05 · untouched 3 days · project paper.talk",
            "       priority M",
        ],
        "{third:#?}"
    );
}

#[test]
fn the_selected_row_is_reverse_video_and_never_looks_like_an_active_one() {
    let mut active = stale_task(1);
    active.start = Some("20261222T080000Z".into());
    let tasks = [active, stale_task(2)];
    let frame = |selected| {
        let env = RenderEnv {
            color: true,
            ..RenderEnv::plain(80)
        };
        render_today_selection(&today_view(&tasks, selected), env).lines
    };
    let row = |lines: &[String], n: u64| {
        let name = format!("Task number {n}");
        lines.iter().find(|l| l.contains(&name)).unwrap().clone()
    };
    // The plain selected row swaps the terminal's colours; the active row is only bold.
    let second = frame(1);
    assert!(
        row(&second, 2).contains("\x1b[7mTask number 2"),
        "{second:#?}"
    );
    assert!(
        row(&second, 1).contains("\x1b[1;39mTask number 1"),
        "{second:#?}"
    );
    assert!(!row(&second, 1).contains("\x1b[7m"), "{second:#?}");
    assert!(!row(&second, 1).contains("\x1b[1;7m"), "{second:#?}");
    // Selecting the active task keeps it bold and adds the swap, with the pointer in front.
    let first = frame(0);
    assert!(
        row(&first, 1).contains("\x1b[1;7mTask number 1"),
        "{first:#?}"
    );
    assert!(row(&first, 1).contains('▸'), "{first:#?}");
    assert!(!row(&first, 2).contains("\x1b[7m"), "{first:#?}");
}

/// A task bugwarrior linked to an issue shows the issue in the printed list, and with its address
/// in Today's details and on its Triage card; an unsafe address is never shown.
#[test]
fn issue_links_show_in_the_printed_list_the_details_and_on_the_triage_card() {
    let mut linked = stale_task(1);
    linked.githuburl = Some("https://github.com/acme/tokenizer/issues/12".into());
    linked.jiraid = Some("PROJ-7".into());
    let mut unsafe_link = stale_task(2);
    unsafe_link.githuburl = Some("javascript:alert(1)".into());
    let tasks = [linked, unsafe_link];
    let printed = render_today_list(&tasks, 0, "paper", false, RenderEnv::plain(60)).join("\n");
    assert!(
        printed.contains("Task number 1  ↗ acme/tokenizer#12"),
        "{printed}"
    );
    assert!(!printed.contains("javascript"), "{printed}");
    let details = |selected| {
        let view = TodayView {
            details: true,
            ..today_view(&tasks, selected)
        };
        render_today_selection(&view, RenderEnv::plain(60)).lines
    };
    let today = details(0);
    let row = today
        .iter()
        .position(|l| l.contains("Task number 1"))
        .unwrap();
    assert_eq!(
        today[row + 1..row + 4],
        [
            "       ↗ GitHub acme/tokenizer#12",
            "         https://github.com/acme/tokenizer/issues/12",
            "       ↗ Jira PROJ-7",
        ],
        "{today:#?}"
    );
    let triage = render_triage_frame(&triage_view(&tasks, 0, None), RenderEnv::plain(80));
    assert!(
        triage.contains(
            &"      ↗ GitHub acme/tokenizer#12  https://github.com/acme/tokenizer/issues/12"
                .to_string()
        ),
        "{triage:#?}"
    );
    let today = details(1);
    let row = today
        .iter()
        .position(|l| l.contains("Task number 2"))
        .unwrap();
    assert_eq!(
        today[row..row + 2],
        [">  #2  Task number 2", "       no details"]
    );
    let triage = render_triage_frame(&triage_view(&tasks, 1, None), RenderEnv::plain(80));
    for frame in [today, triage] {
        assert!(
            !frame.iter().any(|l| l.contains("javascript")),
            "{frame:#?}"
        );
    }
    assert!(
        !render_triage_frame(&triage_view(&tasks, 1, None), RenderEnv::plain(80))
            .iter()
            .any(|l| l.contains('↗'))
    );
}

/// The Today and Triage prompt row shows the typed text around its cursor and fits the width;
/// the keys follow while there is room.
#[test]
fn the_prompt_row_fits_and_shows_the_cursor_where_it_is() {
    let tasks = vec![stale_task(3)];
    let mut edit = crate::ui::line_edit::LineEdit::new("Checked with Ana");
    let prompt_row = |edit: &crate::ui::line_edit::LineEdit, width: usize| -> String {
        let frame = render_today_selection(
            &TodayView {
                footer: Footer::Prompt(PromptLine {
                    label: "Note for #3",
                    edit,
                }),
                ..today_view(&tasks, 0)
            },
            RenderEnv::plain(width),
        );
        frame
            .lines
            .into_iter()
            .find(|line| line.contains("✎ Note for"))
            .expect("prompt row")
    };
    let wide = prompt_row(&edit, 80);
    assert_eq!(
        wide,
        "  ✎ Note for #3: Checked with Ana▏  [Enter] save · [Esc] discard"
    );
    edit.handle(&crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Home,
        crossterm::event::KeyModifiers::NONE,
    ));
    let narrow = prompt_row(&edit, 30);
    assert!(display_width(&narrow) <= 30, "{narrow:?}");
    assert!(narrow.contains("▏Checked"), "{narrow:?}");
    assert!(!narrow.contains("[Enter]"), "{narrow:?}");
}

/// Wednesday, December 23 2026 at `hour`:`minute`.
fn wednesday(hour: u32, minute: u32) -> DateTime<Local> {
    at((2026, 12, 23), (hour, minute, 0))
}

fn at((year, month, day): (i32, u32, u32), (h, m, s): (u32, u32, u32)) -> DateTime<Local> {
    Local
        .with_ymd_and_hms(year, month, day, h, m, s)
        .single()
        .unwrap()
}

/// How Taskwarrior stores `at`.
fn stored(at: DateTime<Local>) -> String {
    at.with_timezone(&chrono::Utc)
        .format("%Y%m%dT%H%M%SZ")
        .to_string()
}

fn due_task(n: u64, due: DateTime<Local>) -> TwTask {
    TwTask {
        due: Some(stored(due)),
        ..stale_task(n)
    }
}

fn plain_at(now: DateTime<Local>, width: usize) -> RenderEnv {
    RenderEnv {
        now,
        ..RenderEnv::plain(width)
    }
}

/// The groups follow the clock to the second: a task due earlier today is overdue, one due now is
/// not yet, and the next seven days end with the seventh.
#[test]
fn todays_groups_follow_the_due_date_and_the_clock() {
    use TodayGroup::{Active, Later, NextSevenDays, NoDate, Overdue, Today};
    let now = wednesday(10, 0);
    let midnight = wednesday(0, 0);
    for (now, due, group) in [
        (now, at((2026, 12, 22), (12, 0, 0)), Overdue),
        (now, midnight, Overdue),
        (now, at((2026, 12, 23), (9, 59, 59)), Overdue),
        (now, now, Today),
        (now, at((2026, 12, 23), (23, 59, 59)), Today),
        (now, at((2026, 12, 24), (0, 0, 0)), NextSevenDays),
        (now, at((2026, 12, 30), (23, 59, 59)), NextSevenDays),
        (now, at((2026, 12, 31), (0, 0, 0)), Later),
        (now, at((2028, 1, 27), (12, 0, 0)), Later),
        (midnight, at((2026, 12, 22), (23, 59, 59)), Overdue),
        (midnight, midnight, Today),
        (midnight, at((2026, 12, 30), (0, 0, 0)), NextSevenDays),
    ] {
        let mut task = due_task(1, due);
        assert_eq!(TodayGroup::of(&task, now), group, "{due} at {now}");
        // A task that waited until a date that has passed is in the group of its due date.
        task.wait = Some(stored(at((2026, 12, 20), (0, 0, 0))));
        assert_eq!(TodayGroup::of(&task, now), group, "{due} at {now}");
        // An active task is in the first group whatever its date.
        task.start = Some(stored(at((2026, 12, 21), (8, 0, 0))));
        assert_eq!(TodayGroup::of(&task, now), Active);
    }
    assert_eq!(TodayGroup::of(&stale_task(1), now), NoDate);
    let mut unreadable = stale_task(1);
    unreadable.due = Some("someday".into());
    assert_eq!(TodayGroup::of(&unreadable, now), NoDate);
}

/// Tasks for every group in an order that has nothing to do with the groups: `(title, due,
/// urgency)`.
fn tasks_for_every_group() -> Vec<TwTask> {
    let mut tasks: Vec<TwTask> = [
        ("No date, calm", None, 1.0),
        ("Much later", Some(at((2028, 1, 27), (12, 0, 0))), 9.0),
        ("Friday", Some(at((2026, 12, 25), (12, 0, 0))), 2.0),
        ("This afternoon", Some(wednesday(15, 30)), 1.0),
        ("No date, urgent", None, 8.0),
        ("Tomorrow, calm", Some(at((2026, 12, 24), (12, 0, 0))), 1.0),
        ("This morning", Some(wednesday(9, 0)), 1.0),
        (
            "Tomorrow, urgent",
            Some(at((2026, 12, 24), (12, 0, 0))),
            7.0,
        ),
        ("Last week", Some(at((2026, 12, 16), (12, 0, 0))), 1.0),
        ("Running", Some(at((2027, 1, 4), (12, 0, 0))), 1.0),
        ("This evening", Some(at((2026, 12, 23), (23, 59, 59))), 5.0),
    ]
    .into_iter()
    .zip(1..)
    .map(|((title, due, urgency), n)| TwTask {
        description: title.into(),
        due: due.map(stored),
        urgency: Some(urgency),
        ..stale_task(n)
    })
    .collect();
    tasks[9].start = Some(stored(wednesday(8, 37)));
    tasks
}

#[test]
fn today_shows_each_group_once_ordered_by_date_and_then_urgency() {
    let now = wednesday(10, 0);
    let mut tasks = tasks_for_every_group();
    tasks[0].priority = Some("H".into());
    arrange_today(&mut tasks, now);
    let frame = render_today_selection(&today_view(&tasks, 0), plain_at(now, 80)).lines;
    assert_eq!(
        frame,
        [
            "◆ Today  [paper] · 11 open",
            "",
            "  Active",
            ">  #10  Running  ▶ 1h 23m  Mon Jan 4",
            "  Overdue",
            "   #9   Last week          7 days ago",
            "   #7   This morning       today 09:00",
            "  Today",
            "   #4   This afternoon     today 15:30",
            "   #11  This evening       today",
            "  Next 7 days",
            "   #8   Tomorrow, urgent   tomorrow",
            "   #6   Tomorrow, calm     tomorrow",
            "   #3   Friday             Friday",
            "  Later",
            "   #2   Much later         Jan 27 2028",
            "  No date",
            "   #5   No date, urgent",
            "   #1   No date, calm                    H",
            "",
            "  [Enter] details · [s] stop · [d] done · [w] wait 7 days · [q] quit · [?] more",
        ],
        "{frame:#?}"
    );
    // Groups without a task are left out.
    let some: Vec<TwTask> = [2, 10]
        .map(|n| tasks.iter().find(|t| t.id == Some(n)).unwrap().clone())
        .to_vec();
    let frame = render_today_selection(&today_view(&some, 0), plain_at(now, 80)).lines;
    let headings: Vec<&String> = frame.iter().filter(|l| is_heading(l)).collect();
    assert_eq!(headings, ["  Later", "  Active"]);
}

/// Whether a row of the Today view is a group's heading.
fn is_heading(row: &str) -> bool {
    let names = [
        "Active",
        "Overdue",
        "Today",
        "Next 7 days",
        "Later",
        "No date",
    ];
    names.contains(&row.trim())
}

/// The list is only arranged when it is read again, while the groups follow the clock: tasks
/// that become overdue on the open screen never tear a group apart.
#[test]
fn todays_order_stays_right_while_time_passes() {
    let mut tasks = tasks_for_every_group();
    arrange_today(&mut tasks, wednesday(10, 0));
    for hours in 0..24 * 30 {
        let later = wednesday(10, 0) + chrono::Duration::hours(hours);
        assert!(
            tasks.iter().map(|t| TodayGroup::of(t, later)).is_sorted(),
            "after {hours} hours"
        );
    }
}

/// Dates and priorities stay in their columns whatever the titles are made of, no row is wider
/// than the window, and in a narrow one the title gives way, not the date.
#[test]
fn todays_dates_stay_in_their_column_at_every_width() {
    let now = wednesday(10, 0);
    let titles = [
        "Short",
        "Compare the two tokenizer outputs on the held-out set and write down every difference",
        "東京の会議のスライドを準備して、来週までに全員に送る",
        "👩‍💻 Pair on the loader fix 👩‍💻 and write up what came out of it for the team",
        "e\u{301}te\u{301} Prüfungsplan für Jörg überarbeiten",
    ];
    let projects = [
        "paper",
        "home",
        "paper.talk",
        "東京",
        "a.very.long.project.name",
    ];
    let mut tasks: Vec<TwTask> = titles
        .iter()
        .zip(projects)
        .zip(1..)
        .map(|((title, project), n)| TwTask {
            description: (*title).into(),
            project: Some(project.into()),
            priority: Some("H".into()),
            ..due_task(n, at((2026, 12, 24), (12, 0, 0)))
        })
        .collect();
    tasks[0].project = None;
    for width in 24..=130 {
        for show_project in [false, true] {
            let view = TodayView {
                show_project,
                ..today_view(&tasks, 1)
            };
            let frame = render_today_selection(&view, plain_at(now, width)).lines;
            // But for the key hints, which the renderer cuts below 28 columns.
            for row in &frame[..frame.len() - 1] {
                assert!(display_width(row) <= width, "{width}: {row:?}");
            }
            let rows: Vec<&String> = frame.iter().filter(|l| l.contains('#')).collect();
            assert_eq!(rows.len(), tasks.len(), "{frame:#?}");
            let column = |row: &str, text: &str| {
                let at = row
                    .rfind(text)
                    .unwrap_or_else(|| panic!("{width}: {row:?}"));
                display_width(&row[..at])
            };
            let date = column(rows[0], "tomorrow");
            assert!(
                rows.iter().all(|row| column(row, "tomorrow") == date),
                "{width}: {frame:#?}"
            );
            if width >= 30 {
                assert!(rows.iter().all(|row| row.ends_with(" H")), "{frame:#?}");
            }
            // The project shows from 40 columns; below that the details name it.
            if width >= 40 || !show_project {
                assert_eq!(
                    rows[1].contains("home"),
                    show_project,
                    "{width}: {frame:#?}"
                );
            }
        }
    }
}

/// Wherever the selection is in a list of 60 tasks, it is on the screen with its group's heading
/// above it, headings stand directly above a task, and the markers count the tasks left out.
#[test]
fn a_long_today_list_scrolls_with_its_headings_in_every_window() {
    let now = wednesday(10, 0);
    let mut tasks: Vec<TwTask> = (1..=60)
        .map(|n| match n {
            1..=2 => TwTask {
                start: Some(stored(wednesday(9, 0))),
                ..stale_task(n)
            },
            // From twelve days ago to 27 days ahead: every group has tasks.
            3..=42 => due_task(
                n,
                wednesday(12, 0) + chrono::Duration::days(i64::try_from(n).unwrap() - 15),
            ),
            _ => stale_task(n),
        })
        .collect();
    arrange_today(&mut tasks, now);
    let moved = StatusMessage::information(format!("✓ Done: {LONG_TASK}")).with_undo();
    for (cols, rows) in [(80, 10), (80, 24), (120, 50), (40, 10), (30, 15)] {
        for selected in 0..tasks.len() {
            for (status, footer, details) in [
                (None, Footer::Keys, false),
                (Some(&moved), Footer::Keys, false),
                (None, Footer::ConfirmDelete, false),
                (None, Footer::Keys, true),
            ] {
                let view = TodayView {
                    status,
                    footer,
                    details,
                    rows,
                    ..today_view(&tasks, selected)
                };
                let frame = render_today_selection(&view, plain_at(now, cols));
                let size = (cols.try_into().unwrap(), rows.try_into().unwrap());
                let shown = measured_selection(&frame, size);
                let shown: Vec<&str> = shown.lines().collect();
                let task = &tasks[selected];
                let badge = format!(">  #{} ", task.id.unwrap());
                let at = shown
                    .iter()
                    .position(|row| row.starts_with(&badge))
                    .unwrap_or_else(|| panic!("{cols}x{rows}, {selected}: {shown:#?}"));
                let is_task = |row: &str| row.contains('#') && !row.contains("Delete");
                for (n, row) in shown.iter().enumerate().filter(|(_, row)| is_heading(row)) {
                    assert!(is_task(shown[n + 1]), "{row:?}: {shown:#?}");
                }
                let heading = shown[..at].iter().rev().find(|row| is_heading(row));
                let group = match TodayGroup::of(task, now) {
                    TodayGroup::Active => "Active",
                    TodayGroup::Overdue => "Overdue",
                    TodayGroup::Today => "Today",
                    TodayGroup::NextSevenDays => "Next 7 days",
                    TodayGroup::Later => "Later",
                    TodayGroup::NoDate => "No date",
                };
                assert_eq!(heading.map(|row| row.trim()), Some(group), "{shown:#?}");
                // A window with the whole frame says how many tasks are beyond it.
                if shown.len() == frame.lines.len() {
                    let count = |arrow: &str| {
                        let row = shown.iter().find_map(|row| row.trim().strip_prefix(arrow));
                        row.map_or(0, |row| {
                            row.split(' ').next().unwrap().parse::<usize>().unwrap()
                        })
                    };
                    let listed = shown.iter().filter(|row| is_task(row)).count();
                    assert_eq!(count("↑ ") + listed + count("↓ "), 60, "{shown:#?}");
                } else {
                    let position = format!("  {} of 60", selected + 1);
                    assert!(shown.contains(&position.as_str()), "{shown:#?}");
                }
            }
        }
    }
}

/// The question whether to delete a task names it and offers both answers at every width, in
/// place of the key hints.
#[test]
fn the_delete_question_names_the_task_at_every_width() {
    let mut task = stale_task(5);
    task.description = "Submit the camera-ready abstract".into();
    let tasks = [task];
    let bottom = |width| {
        let today = TodayView {
            footer: Footer::ConfirmDelete,
            ..today_view(&tasks, 0)
        };
        let triage = TriageView {
            footer: Footer::ConfirmDelete,
            ..triage_view(&tasks, 0, None)
        };
        let env = RenderEnv::plain(width);
        let [today, triage] = [
            render_today_selection(&today, env).lines,
            render_triage_selection(&triage, env).lines,
        ]
        .map(|lines| {
            let at = lines.iter().position(|l| l.contains("Delete")).unwrap();
            lines[at..].to_vec()
        });
        assert_eq!(today, triage);
        today
    };
    assert_eq!(
        bottom(80),
        ["  ⚠ Delete #5 Submit the camera-ready abstract? [y] yes · [Esc] keep it"]
    );
    assert_eq!(
        bottom(60),
        ["  ⚠ Delete #5 Submit the camera-re…? [y] yes · [Esc] keep it"]
    );
    assert_eq!(
        bottom(40),
        [
            "  ⚠ Delete #5 Submit the camera-ready …?",
            "  [y] yes · [Esc] keep it"
        ]
    );
    for width in 24..=130 {
        let rows = bottom(width);
        assert!(rows[0].starts_with("  ⚠ Delete #5 Submit"), "{rows:?}");
        assert!(
            rows.last().unwrap().contains("[y] yes · [Esc] "),
            "{rows:?}"
        );
        assert!(
            rows.iter().all(|row| display_width(row) <= width),
            "{width}: {rows:?}"
        );
    }
}

/// A message wraps instead of losing its end, and never tears `[u] undo` apart.
#[test]
fn a_status_message_wraps_and_keeps_its_undo_hint() {
    let late = StatusMessage::warning(
        "Waits until Wed Dec 30, after its due date (Fri Dec 25): Send draft to the editor",
    )
    .with_undo();
    let tasks = [stale_task(1)];
    let rows = |width: usize| {
        let view = TodayView {
            status: Some(&late),
            ..today_view(&tasks, 0)
        };
        let lines = render_today_selection(&view, RenderEnv::plain(width)).lines;
        let end = lines.iter().position(String::is_empty).unwrap();
        lines[1..end].to_vec()
    };
    assert_eq!(
        rows(60),
        [
            "  ⚠ Waits until Wed Dec 30, after its due date (Fri Dec 25):",
            "    Send draft to the editor · [u] undo",
        ]
    );
    for width in 24..=130 {
        let rows = rows(width);
        assert!(rows.last().unwrap().ends_with("[u] undo"), "{rows:?}");
        assert!(rows.iter().all(|row| display_width(row) <= width));
        let words = rows.join(" ").replace(" · ", " ");
        assert_eq!(
            words.split_whitespace().collect::<Vec<_>>().join(" "),
            format!("⚠ {} [u] undo", late.text)
        );
    }
}

/// Without a task Today says so and names what to do next; Triage says that it is through.
#[test]
fn empty_lists_name_the_next_step() {
    let today = |scope, show_project| {
        let view = TodayView {
            scope,
            show_project,
            ..today_view(&[], 0)
        };
        let frame = render_today_selection(&view, RenderEnv::plain(80));
        // `u` still takes back the change that emptied the list.
        assert!(frame.layout((80, 24)).can_act);
        frame.lines
    };
    assert_eq!(
        today("paper", false),
        [
            "◆ Today  [paper] · 0 open",
            "",
            "  No open tasks in paper.",
            "  Add one with `taskvoice add \"Send draft\"`, or see every project with",
            "  `taskvoice today --all`.",
            "",
            "  [u] undo · [q] quit · [?] more",
        ]
    );
    assert_eq!(
        today("all projects", true)[2..4],
        [
            "  No open tasks in any project.",
            "  Add one with `taskvoice add \"Send draft\"`.",
        ]
    );
    let tasks = [stale_task(1), stale_task(2)];
    assert_eq!(
        render_triage_frame(&triage_view(&tasks, 2, None), RenderEnv::plain(80)),
        [
            "◆ Triage  [paper] · 2 of 2",
            "",
            "  ✓ That was the last task.",
            "",
            "  [Enter] quit · [k] back · [u] undo · [?] more",
        ]
    );
}

/// Triage names the age and, only where it is not the list's own, the project; a task touched
/// today has no age.
#[test]
fn triage_shows_the_age_and_another_project_of_a_task() {
    let now = wednesday(10, 0);
    let mut tasks = [stale_task(12), stale_task(3)];
    tasks[0].modified = Some(stored(at((2026, 11, 8), (9, 0, 0))));
    tasks[1].modified = Some(stored(wednesday(9, 0)));
    tasks[1].project = Some("home".into());
    let card = |index| {
        let view = triage_view(&tasks, index, None);
        let lines = render_triage_frame(&view, plain_at(now, 80));
        lines[..lines.len() - 2].to_vec()
    };
    assert_eq!(
        card(0),
        [
            "◆ Triage  [paper] · 1 of 2",
            "",
            "  #12  Task number 12",
            "       untouched 45 days",
        ]
    );
    assert_eq!(card(1)[2..], ["  #3  Task number 3", "      project home"]);
}

/// Colour marks only what needs attention: in Today the header's icon, what is overdue and what
/// is active.
#[test]
fn today_colours_only_overdue_and_active_tasks() {
    let now = wednesday(10, 0);
    let mut tasks = tasks_for_every_group();
    for task in &mut tasks {
        task.priority = Some("H".into());
        task.project = Some("home".into());
    }
    arrange_today(&mut tasks, now);
    let env = RenderEnv {
        color: true,
        ..plain_at(now, 100)
    };
    let view = TodayView {
        show_project: true,
        ..today_view(&tasks, 5)
    };
    let lines = render_today_selection(&view, env).lines;
    let coloured: Vec<String> = lines
        .iter()
        .flat_map(|line| line.split("\x1b[").skip(1))
        .filter_map(|part| part.split_once('m'))
        .filter(|(code, _)| !matches!(*code, "0" | "39" | "1;39" | "2" | "7" | "1;7" | "7;1"))
        .map(|(_, text)| text.trim().to_string())
        .collect();
    assert_eq!(
        coloured,
        [
            "◆",
            "Active",
            "▶ 1h 23m",
            "Overdue",
            "7 days ago",
            "today 09:00"
        ],
        "{lines:#?}"
    );
}

#[test]
fn review_audit_ui_edge_cases() {
    // 1. Thinking frame redacts API-key-like model names.
    let key = concat!("sk", "-proj-SECRETKEY0123456789abcdefghij");
    let frame = render_thinking_frame(
        Progress::start(key),
        Some("what is due?"),
        "paper",
        RenderEnv::plain(80),
    )
    .join("\n");
    assert!(!frame.contains(key), "{frame}");
    assert!(frame.contains(crate::config::HIDDEN_MODEL), "{frame}");

    // 2. Colored silence countdown does not paint "Stopping" amber (only leading "⚠ " is amber).
    let meter = WaveformMeter::new(16);
    let silence = render_recording_frame(
        &meter,
        &RecordingStatus {
            elapsed: Duration::from_secs(5),
            paused: false,
            microphone: "Mic",
            stream_warning: None,
            confirm_discard: false,
            stopping_in_secs: Some(2),
            then: AfterRecording::Review,
        },
        None,
        RenderEnv {
            color: true,
            ..RenderEnv::plain(80)
        },
    );
    let bottom = silence.last().unwrap();
    assert!(bottom.contains("Stopping in 2s"), "{bottom:?}");
    assert!(!bottom.contains("\x1b[33m"), "{bottom:?}");

    // 3. Narrow Today sweep (20..=80) with active task & long ID/date never exceeds width and
    // emits no trailing colored spaces.
    let now = wednesday(10, 0);
    let mut active = due_task(12345, at((2026, 12, 10), (9, 0, 0)));
    active.start = Some(stored(wednesday(8, 0)));
    active.project = Some("very.long.project".into());
    active.priority = Some("H".into());
    let tasks = [active, stale_task(99999)];
    for width in 20..=80 {
        let env = RenderEnv {
            color: true,
            ..plain_at(now, width)
        };
        let lines = render_today_selection(
            &TodayView {
                show_project: true,
                ..today_view(&tasks, 0)
            },
            env,
        )
        .lines;
        for row in &lines[..lines.len() - 1] {
            assert!(
                display_width(&strip_ansi(row)) <= width,
                "width {width}: {row:?}"
            );
            assert!(!strip_ansi(row).ends_with(' '), "width {width}: {row:?}");
        }
    }

    // 4. Empty Triage never shows "1 of 0".
    let empty_triage = render_triage_frame(&triage_view(&[], 0, None), RenderEnv::plain(80));
    assert!(
        !empty_triage.join("\n").contains("1 of 0"),
        "{empty_triage:#?}"
    );

    // 5. Unstructured failure screen for an inbox capture omits `[s]` and shows `[Esc] leave`.
    let inbox_words = UnstructuredWords {
        transcript: "remember to email Ana",
        problem: "The language model is not reachable.",
        details: &[],
        can_ask_again: true,
        input: CaptureInput::Text,
        leaving: LeavingReview::KeepsInInbox,
    };
    let inbox_frame =
        render_unstructured_choice_frame(&inbox_words, Some("paper"), false, RenderEnv::plain(80))
            .join("\n");
    assert!(
        !inbox_frame.contains("[s] keep in the inbox"),
        "{inbox_frame}"
    );
    assert!(inbox_frame.contains("[Esc] leave"), "{inbox_frame}");

    // 6. Edit receipt shows cleared fields & removed tags from UndoEffect and formats newly-set
    // due/priority without `no ... →`.
    let env = RenderEnv {
        now: Local.with_ymd_and_hms(2026, 12, 23, 9, 0, 0).unwrap(),
        ..RenderEnv::plain(usize::MAX)
    };
    let cleared = CommittedItem {
        kind: CommittedKind::Update,
        id: Some(5),
        uuid: Some("55555555-5555-4555-8555-555555555555".into()),
        description: "Send draft".into(),
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: Vec::new(),
        annotation: None,
        warning: None,
        prior_state: Some(PriorTaskState {
            description: "Send draft".into(),
            project: Some("thesis".into()),
            due: None,
            wait: None,
            priority: None,
            tags: vec!["old".into()],
            was_active: false,
        }),
        undo: Some(crate::history::UndoEffect::fixture_cleared(
            crate::domain::Field::Project,
            "thesis",
            Some("old"),
        )),
    };
    let receipt = render_permanent_receipt(&[cleared], "finding", false, env);
    assert!(receipt.contains("proj:thesis → no project"), "{receipt}");
    assert!(receipt.contains("−#old"), "{receipt}");

    let newly_set = CommittedItem {
        kind: CommittedKind::Update,
        id: Some(6),
        uuid: Some("66666666-6666-4666-8666-666666666666".into()),
        description: "Send draft".into(),
        project: None,
        due: Some("2026-12-30".into()),
        wait: None,
        priority: Some(Priority::H),
        tags: Vec::new(),
        annotation: None,
        warning: None,
        prior_state: Some(PriorTaskState {
            description: "Send draft".into(),
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: Vec::new(),
            was_active: false,
        }),
        undo: None,
    };
    let receipt = render_permanent_receipt(&[newly_set], "finding", false, env);
    assert!(receipt.contains("due:Wed Dec 30 · in 7d"), "{receipt}");
    assert!(receipt.contains("P:H"), "{receipt}");
    assert!(!receipt.contains("no due"), "{receipt}");
    assert!(!receipt.contains("no priority"), "{receipt}");
}
