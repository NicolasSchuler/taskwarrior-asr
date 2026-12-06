use std::future::Future;
use std::time::Duration;

use serde::Serialize;

use crate::asr::AsrClient;
use crate::audio::probe_microphone;
use crate::config::{Config, is_valid_env_var_name};
use crate::install::detect_integrations;
use crate::kitty;
use crate::llm::LlmClient;
use crate::poll_cancel_key;
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{CheckStatus, DoctorRow, render_doctor_frame};
use crate::ui::{TerminalGuard, UiContext};

#[derive(Debug, Clone, Default)]
pub struct DoctorOptions {
    pub skip_mic: bool,
    pub taskwarrior: Option<TaskwarriorClient>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorCheckResult {
    pub name: String,
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub all_passed: bool,
    pub checks: Vec<DoctorCheckResult>,
}

/// Run the live animated diagnostic checklist (`taskvoice doctor`).
pub async fn run_doctor(
    cfg: &Config,
    ui: UiContext,
    json_output: bool,
) -> anyhow::Result<DoctorReport> {
    run_doctor_with_options(cfg, ui, json_output, DoctorOptions::default()).await
}

fn check_missing_api_key_env(
    resolved_key: Option<String>,
    api_key_env: Option<&str>,
) -> Option<String> {
    if resolved_key.is_some() {
        return None;
    }
    let env_name = api_key_env.map(str::trim).filter(|s| !s.is_empty())?;
    if !is_valid_env_var_name(env_name) {
        return None;
    }
    Some(format!(
        "env var `{env_name}` is not set (export {env_name}=... or run `taskvoice init`)"
    ))
}

/// Run `doctor` with injectable Taskwarrior client and optional `--skip-mic` (for CI / tests).
pub async fn run_doctor_with_options(
    cfg: &Config,
    ui: UiContext,
    json_output: bool,
    opts: DoctorOptions,
) -> anyhow::Result<DoctorReport> {
    let mut rows = vec![
        DoctorRow {
            label: "Taskwarrior".into(),
            status: CheckStatus::Pending,
            detail: "waiting…".into(),
        },
        DoctorRow {
            label: "Microphone".into(),
            status: CheckStatus::Pending,
            detail: "waiting…".into(),
        },
        DoctorRow {
            label: "ASR endpoint".into(),
            status: CheckStatus::Pending,
            detail: "waiting…".into(),
        },
        DoctorRow {
            label: "LLM + JSON".into(),
            status: CheckStatus::Pending,
            detail: "waiting…".into(),
        },
        DoctorRow {
            label: "Integrations".into(),
            status: CheckStatus::Pending,
            detail: "waiting…".into(),
        },
    ];

    let mut guard = if !json_output && ui.is_tty {
        Some(TerminalGuard::enter(ui)?)
    } else {
        None
    };

    let mut renderer = if !json_output {
        Some(InlineRenderer::new(ui))
    } else {
        None
    };
    let mut tick = 0usize;

    // 1. Taskwarrior binary, version & rc/store readiness
    rows[0].status = CheckStatus::Running;
    rows[0].detail = "checking `task`…".into();
    let tw = opts.taskwarrior.unwrap_or_default();
    let Some(tw_check) = run_with_spinner(&mut renderer, &rows, &mut tick, ui, async {
        tokio::task::spawn_blocking(move || (tw.version(), tw.check_ready())).await
    })
    .await
    else {
        cleanup_doctor(&mut renderer, &mut guard);
        anyhow::bail!("doctor cancelled");
    };

    match tw_check {
        Ok((Ok(ver), Ok(()))) => {
            rows[0].status = CheckStatus::Pass;
            rows[0].detail = format!("task {ver} (ready)");
        }
        Ok((Ok(ver), Err(e))) => {
            rows[0].status = CheckStatus::Fail;
            rows[0].detail = format!(
                "task {ver} installed, but store not initialized ({e}) — run `task` once to create ~/.taskrc"
            );
        }
        Ok((Err(e), _)) => {
            rows[0].status = CheckStatus::Fail;
            rows[0].detail = format!("{e} (install Taskwarrior 3.x or 2.x)");
        }
        Err(e) => {
            rows[0].status = CheckStatus::Fail;
            rows[0].detail = format!("task check failed: {e}");
        }
    }

    // 2. Microphone capture & signal check
    if opts.skip_mic {
        rows[1].status = CheckStatus::Warn;
        rows[1].detail = "skipped (--skip-mic)".into();
    } else {
        rows[1].status = CheckStatus::Running;
        rows[1].detail = "sampling microphone…".into();
        let preferred_device = cfg.audio.device.clone();
        let Some(mic_res) = run_with_spinner(&mut renderer, &rows, &mut tick, ui, async move {
            tokio::task::spawn_blocking(move || {
                probe_microphone(preferred_device.as_deref(), Duration::from_millis(1600))
            })
            .await
        })
        .await
        else {
            cleanup_doctor(&mut renderer, &mut guard);
            anyhow::bail!("doctor cancelled");
        };

        match mic_res {
            Ok(Ok((dev_name, max_rms, frames))) => {
                if max_rms >= 0.001 {
                    rows[1].status = CheckStatus::Pass;
                    rows[1].detail =
                        format!("{dev_name} (live signal peak RMS {max_rms:.4}, {frames} ticks)");
                } else {
                    rows[1].status = CheckStatus::Warn;
                    rows[1].detail = format!(
                        "{dev_name} opened, near-silent (peak RMS {max_rms:.4}) — check mic mute/permissions"
                    );
                }
            }
            Ok(Err(e)) => {
                rows[1].status = CheckStatus::Fail;
                rows[1].detail = e.to_string();
            }
            Err(e) => {
                rows[1].status = CheckStatus::Fail;
                rows[1].detail = format!("mic probe panicked: {e}");
            }
        }
    }

    // 3. ASR endpoint reachability (with explicit missing api_key_env check)
    rows[2].status = CheckStatus::Running;
    rows[2].detail = format!("probing {}…", cfg.asr.base_url);
    if let Some(env_err) =
        check_missing_api_key_env(cfg.asr.resolve_api_key(), cfg.asr.api_key_env.as_deref())
    {
        rows[2].status = CheckStatus::Fail;
        rows[2].detail = env_err;
    } else {
        let asr_cfg = cfg.asr.clone();
        let Some(asr_res) = run_with_spinner(&mut renderer, &rows, &mut tick, ui, async move {
            let client = AsrClient::new(asr_cfg)?;
            client.health_check().await
        })
        .await
        else {
            cleanup_doctor(&mut renderer, &mut guard);
            anyhow::bail!("doctor cancelled");
        };
        match asr_res {
            Ok(msg) => {
                rows[2].status = CheckStatus::Pass;
                rows[2].detail = format!("{msg} · model {}", cfg.asr.model);
            }
            Err(e) => {
                rows[2].status = CheckStatus::Fail;
                rows[2].detail = e.to_string();
            }
        }
    }

    // 4. LLM endpoint reachability + JSON compliance (with explicit missing api_key_env check)
    rows[3].status = CheckStatus::Running;
    rows[3].detail = format!("testing JSON mode on {}…", cfg.llm.model);
    if let Some(env_err) =
        check_missing_api_key_env(cfg.llm.resolve_api_key(), cfg.llm.api_key_env.as_deref())
    {
        rows[3].status = CheckStatus::Fail;
        rows[3].detail = env_err;
    } else {
        let llm_cfg = cfg.llm.clone();
        let Some(llm_res) = run_with_spinner(&mut renderer, &rows, &mut tick, ui, async move {
            let client = LlmClient::new(llm_cfg)?;
            client.doctor_check().await
        })
        .await
        else {
            cleanup_doctor(&mut renderer, &mut guard);
            anyhow::bail!("doctor cancelled");
        };
        match llm_res {
            Ok(msg) => {
                rows[3].status = CheckStatus::Pass;
                rows[3].detail = msg;
            }
            Err(e) => {
                rows[3].status = CheckStatus::Fail;
                rows[3].detail = e.to_string();
            }
        }
    }

    // 5. Kitty, shell & Antigravity integration status
    rows[4].status = CheckStatus::Running;
    rows[4].detail = "inspecting Kitty / shell / agy…".into();
    let status = detect_integrations();
    let mut parts = Vec::new();
    if kitty::is_kitty() {
        if kitty::is_tmux() {
            parts.push("Kitty inside tmux (OS notifications fallback)".to_string());
        } else {
            parts.push("running inside Kitty (OSC 99 ready)".to_string());
        }
    } else if status.kitty_conf_configured {
        parts.push("kitty.conf bound".to_string());
    } else {
        parts.push("Kitty binding not yet installed (`taskvoice install kitty`)".to_string());
    }
    if status.agy_mcp_configured {
        parts.push("agy MCP registered".to_string());
    } else {
        parts.push("agy MCP optional (`taskvoice install agy`)".to_string());
    }
    rows[4].status = if kitty::is_kitty() || status.kitty_conf_configured {
        CheckStatus::Pass
    } else {
        CheckStatus::Warn
    };
    rows[4].detail = parts.join(" · ");

    cleanup_doctor(&mut renderer, &mut guard);

    let report = DoctorReport {
        all_passed: rows.iter().all(|r| r.status != CheckStatus::Fail),
        checks: rows
            .iter()
            .map(|r| DoctorCheckResult {
                name: r.label.clone(),
                status: match r.status {
                    CheckStatus::Pass => "pass",
                    CheckStatus::Warn => "warn",
                    CheckStatus::Fail => "fail",
                    CheckStatus::Pending => "pending",
                    CheckStatus::Running => "running",
                }
                .to_string(),
                detail: r.detail.clone(),
            })
            .collect(),
    };

    if json_output {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        for line in render_doctor_frame(&rows, 0, ui.color, false) {
            println!("{line}");
        }
    }

    Ok(report)
}

fn cleanup_doctor(renderer: &mut Option<InlineRenderer>, guard: &mut Option<TerminalGuard>) {
    if let Some(r) = renderer.as_mut() {
        let _ = r.clear();
    }
    if let Some(g) = guard.as_mut() {
        g.restore();
    }
}

async fn run_with_spinner<T, F>(
    renderer: &mut Option<InlineRenderer>,
    rows: &[DoctorRow],
    tick: &mut usize,
    ui: UiContext,
    fut: F,
) -> Option<T>
where
    F: Future<Output = T>,
{
    if let Some(r) = renderer.as_mut() {
        let frame = render_doctor_frame(rows, *tick, ui.color, ui.animations);
        let _ = r.render(&frame);
    }
    if !ui.is_tty || renderer.is_none() {
        return Some(fut.await);
    }

    let mut pinned = Box::pin(fut);
    let mut interval = tokio::time::interval(Duration::from_millis(80));
    // Skip immediate first tick since we already drew the initial frame above.
    interval.tick().await;

    loop {
        tokio::select! {
            res = &mut pinned => return Some(res),
            _ = interval.tick() => {
                if poll_cancel_key(ui) {
                    return None;
                }
                if ui.animations {
                    *tick = tick.wrapping_add(1);
                    if let Some(r) = renderer.as_mut() {
                        let frame = render_doctor_frame(rows, *tick, ui.color, true);
                        let _ = r.render(&frame);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AsrConfig, LlmConfig};
    use serde_json::json;
    use std::fs;
    use std::process::Command;
    use tempfile::TempDir;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn doctor_reports_pass_fail_and_missing_api_key_env() {
        let asr = MockServer::start().await;
        let llm = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .mount(&asr)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": "{\"ok\": true}"}}]
            })))
            .mount(&llm)
            .await;

        let tmp = TempDir::new().unwrap();
        let data = tmp.path().join("data");
        let taskrc = tmp.path().join("taskrc");
        fs::create_dir_all(&data).unwrap();
        fs::write(&taskrc, format!("data.location={}\n", data.display())).unwrap();

        let tw_installed = Command::new("task").arg("--version").output().is_ok();
        let cfg = Config {
            asr: AsrConfig {
                base_url: format!("{}/v1", asr.uri()),
                model: "whisper-large-v3".into(),
                ..Default::default()
            },
            llm: LlmConfig {
                base_url: format!("{}/v1", llm.uri()),
                model: "qwen3".into(),
                ..Default::default()
            },
            ..Default::default()
        };

        let report = run_doctor_with_options(
            &cfg,
            UiContext::plain_for_tests(80),
            true,
            DoctorOptions {
                skip_mic: true,
                taskwarrior: Some(TaskwarriorClient::with_isolated_store(
                    "task", &taskrc, &data,
                )),
            },
        )
        .await
        .unwrap();

        if tw_installed {
            assert!(report.all_passed, "report={report:?}");
            assert_eq!(report.checks[0].status, "pass");
        }
        assert_eq!(report.checks[1].status, "warn"); // skipped mic
        assert_eq!(report.checks[2].status, "pass");
        assert_eq!(report.checks[3].status, "pass");

        // Missing api_key_env must explicitly fail even when mock server is reachable.
        let unset_env_cfg = Config {
            asr: AsrConfig {
                base_url: format!("{}/v1", asr.uri()),
                api_key_env: Some("TASKVOICE_TEST_DEFINITELY_UNSET_999".into()),
                ..Default::default()
            },
            llm: LlmConfig {
                base_url: format!("{}/v1", llm.uri()),
                api_key_env: Some("TASKVOICE_TEST_DEFINITELY_UNSET_999".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let env_fail = run_doctor_with_options(
            &unset_env_cfg,
            UiContext::plain_for_tests(80),
            true,
            DoctorOptions {
                skip_mic: true,
                taskwarrior: Some(TaskwarriorClient::with_isolated_store(
                    "task", &taskrc, &data,
                )),
            },
        )
        .await
        .unwrap();
        assert!(!env_fail.all_passed);
        assert_eq!(env_fail.checks[2].status, "fail");
        assert!(env_fail.checks[2].detail.contains("not set"));
        assert_eq!(env_fail.checks[3].status, "fail");
        assert!(env_fail.checks[3].detail.contains("not set"));

        // Failing endpoints surface clean failure statuses.
        let bad_cfg = Config {
            asr: AsrConfig {
                base_url: "http://127.0.0.1:1/v1".into(),
                ..Default::default()
            },
            llm: LlmConfig {
                base_url: "http://127.0.0.1:1/v1".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let fail_report = run_doctor_with_options(
            &bad_cfg,
            UiContext::plain_for_tests(80),
            true,
            DoctorOptions {
                skip_mic: true,
                taskwarrior: Some(TaskwarriorClient::with_isolated_store(
                    "task", &taskrc, &data,
                )),
            },
        )
        .await
        .unwrap();

        assert!(!fail_report.all_passed);
        assert_eq!(fail_report.checks[2].status, "fail");
        assert_eq!(fail_report.checks[3].status, "fail");
    }

    #[tokio::test]
    async fn doctor_accepts_inline_or_override_api_key_and_fails_broken_taskwarrior() {
        let asr = MockServer::start().await;
        let llm = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .mount(&asr)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": "{\"ok\": true}"}}]
            })))
            .mount(&llm)
            .await;

        let tmp = TempDir::new().unwrap();
        let missing_rc = tmp.path().join("does-not-exist-rc");
        let missing_data = tmp.path().join("missing-data");

        // Inline api_key (same path as TASKVOICE_*_API_KEY env override) must NOT fail when api_key_env is unset.
        let cfg = Config {
            asr: AsrConfig {
                base_url: format!("{}/v1", asr.uri()),
                api_key: Some("sk-override-key".into()),
                api_key_env: Some("TASKVOICE_TEST_DEFINITELY_UNSET_999".into()),
                ..Default::default()
            },
            llm: LlmConfig {
                base_url: format!("{}/v1", llm.uri()),
                api_key: Some("sk-override-key".into()),
                api_key_env: Some("TASKVOICE_TEST_DEFINITELY_UNSET_999".into()),
                ..Default::default()
            },
            ..Default::default()
        };

        let report = run_doctor_with_options(
            &cfg,
            UiContext::plain_for_tests(80),
            true,
            DoctorOptions {
                skip_mic: true,
                taskwarrior: Some(TaskwarriorClient::with_isolated_store(
                    "task-nonexistent-binary-xyz",
                    &missing_rc,
                    &missing_data,
                )),
            },
        )
        .await
        .unwrap();

        // Missing/broken Taskwarrior MUST fail (not warn).
        assert_eq!(report.checks[0].status, "fail");
        assert!(!report.all_passed);
        // ASR & LLM checks pass because resolved API key is present!
        assert_eq!(report.checks[2].status, "pass");
        assert_eq!(report.checks[3].status, "pass");
    }
}
