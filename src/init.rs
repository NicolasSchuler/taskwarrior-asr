use std::io::{self, Write};
use std::path::Path;

use crate::audio::list_input_devices;
use crate::config::{Config, OverlayExit, default_config_path, looks_like_literal_secret};
use crate::install;
use crate::ui::style;

/// Interactive two-minute onboarding wizard (`taskvoice init`).
/// Configures ASR/LLM endpoints, API key env vars (or chmod 0600 inline keys when pasted),
/// audio device, finding/note tag preference, and optional Kitty integration.
pub fn run_init(explicit_config: Option<&Path>, color: bool) -> anyhow::Result<()> {
    let config_path = match explicit_config {
        Some(p) => p.to_path_buf(),
        None => default_config_path()?,
    };

    let mut cfg = if config_path.exists() {
        match Config::load_from_file(&config_path) {
            Ok(existing) => existing,
            Err(err) => {
                anyhow::bail!(
                    "{err}\nRefusing to overwrite malformed config automatically — fix the syntax error or move {} aside before running `taskvoice init`.",
                    config_path.display()
                );
            }
        }
    } else {
        Config::default()
    };

    println!(
        "{}",
        style::cyan_bold(color, "◆ taskvoice init — two-minute setup")
    );
    println!(
        "  {}\n",
        style::dim(color, &format!("Config path: {}", config_path.display()))
    );

    // 1. ASR setup
    println!(
        "{}",
        style::white_bold(color, "1. Speech-to-Text (OpenAI-compatible ASR)")
    );
    cfg.asr.base_url = prompt_line("   ASR base URL", &cfg.asr.base_url)?;
    cfg.asr.model = prompt_line("   ASR model", &cfg.asr.model)?;
    let asr_auth_default =
        auth_prompt_default(cfg.asr.api_key_env.as_deref(), cfg.asr.api_key.as_deref());
    let asr_auth = prompt_line(
        "   ASR API key env var (e.g. OPENAI_API_KEY) or paste key directly (blank/'none' for unauthenticated)",
        &asr_auth_default,
    )?;
    let (asr_key, asr_env) = classify_auth_input(
        &asr_auth,
        cfg.asr.api_key.as_deref(),
        cfg.asr.api_key_env.as_deref(),
    );
    if asr_key.is_some() && asr_auth != "<saved inline key>" {
        println!(
            "   {}",
            style::dim(
                color,
                "Detected literal API key — saving as `asr.api_key` with chmod 600."
            )
        );
    }
    cfg.asr.api_key = asr_key;
    cfg.asr.api_key_env = asr_env;

    let lang_default = cfg.asr.language.as_deref().unwrap_or("");
    let lang = prompt_line(
        "   ASR language hint (e.g. en, de — blank for auto-detect)",
        lang_default,
    )?;
    cfg.asr.language = (!lang.trim().is_empty()).then(|| lang.trim().to_string());
    println!();

    // 2. LLM setup
    println!(
        "{}",
        style::white_bold(color, "2. Structuring & Q&A LLM (OpenAI-compatible Chat)")
    );
    cfg.llm.base_url = prompt_line("   LLM base URL", &cfg.llm.base_url)?;
    cfg.llm.model = prompt_line("   LLM model", &cfg.llm.model)?;
    // If LLM shares the same base_url as ASR and doesn't have its own key yet, inherit ASR auth as default.
    let same_endpoint =
        cfg.llm.base_url.trim_end_matches('/') == cfg.asr.base_url.trim_end_matches('/');
    let inherited_key =
        if same_endpoint && cfg.llm.api_key.is_none() && cfg.llm.api_key_env.is_none() {
            cfg.asr.api_key.as_deref()
        } else {
            cfg.llm.api_key.as_deref()
        };
    let inherited_env =
        if same_endpoint && cfg.llm.api_key.is_none() && cfg.llm.api_key_env.is_none() {
            cfg.asr.api_key_env.as_deref()
        } else {
            cfg.llm.api_key_env.as_deref()
        };
    let llm_auth_default = auth_prompt_default(inherited_env, inherited_key);
    let llm_auth = prompt_line(
        "   LLM API key env var (e.g. OPENAI_API_KEY) or paste key directly (blank/'none' for unauthenticated)",
        &llm_auth_default,
    )?;
    let (llm_key, llm_env) = classify_auth_input(&llm_auth, inherited_key, inherited_env);
    if llm_key.is_some() && llm_auth != "<saved inline key>" {
        println!(
            "   {}",
            style::dim(
                color,
                "Detected literal API key — saving as `llm.api_key` with chmod 600."
            )
        );
    }
    cfg.llm.api_key = llm_key;
    cfg.llm.api_key_env = llm_env;
    println!();

    // 3. Audio input device
    println!("{}", style::white_bold(color, "3. Microphone Input"));
    let devices = list_input_devices();
    if devices.is_empty() {
        println!(
            "   {}",
            style::amber(color, "No input devices enumerated; using system default.")
        );
    } else {
        for (idx, name) in devices.iter().enumerate() {
            println!("   [{}] {name}", idx + 1);
        }
        let dev_default = cfg.audio.device.as_deref().unwrap_or("default");
        let choice = prompt_line(
            "   Device number or name ('default' for OS default)",
            dev_default,
        )?;
        let trimmed = choice.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
            cfg.audio.device = None;
        } else if let Ok(idx) = trimmed.parse::<usize>()
            && idx >= 1
            && idx <= devices.len()
        {
            cfg.audio.device = Some(devices[idx - 1].clone());
        } else {
            cfg.audio.device = Some(trimmed.to_string());
        }
    }
    println!();

    // 4. Behavior & Kitty overlay preferences
    println!(
        "{}",
        style::white_bold(color, "4. Workflow & Kitty Preferences")
    );
    let tag_input = prompt_line(
        "   Tag for logged findings/notes (e.g. finding, note, notes)",
        &cfg.behavior.finding_tag,
    )?;
    if let Some(clean) = crate::taskwarrior::sanitize_tag(&tag_input) {
        cfg.behavior.finding_tag = clean;
    }

    let overlay_default = match cfg.ui.overlay_exit {
        OverlayExit::Notify => "notify",
        OverlayExit::Pause => "pause",
        OverlayExit::Instant => "instant",
    };
    let overlay_choice = prompt_line(
        "   Kitty overlay exit mode (notify | pause | instant)",
        overlay_default,
    )?;
    if let Some(mode) = OverlayExit::parse(&overlay_choice) {
        cfg.ui.overlay_exit = mode;
    }

    cfg.save_to_file(&config_path)?;
    println!(
        "\n{} Saved {}",
        style::green(color, "✓"),
        config_path.display()
    );

    let install_kitty = prompt_line(
        "Append Kitty overlay keybindings (ctrl+shift+v / ctrl+shift+a) to ~/.config/kitty/kitty.conf? [y/N]",
        "N",
    )?;
    if matches!(
        install_kitty.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ) {
        let msg = install::install_kitty(true)?;
        println!("{msg}");
    } else {
        println!(
            "  {}",
            style::dim(
                color,
                "Tip: run `taskvoice install kitty`, `taskvoice install shell`, or `taskvoice install agy` anytime."
            )
        );
    }

    println!(
        "  {}",
        style::cyan(
            color,
            "Next step: run `taskvoice doctor` to verify mic, ASR, LLM, and Taskwarrior."
        )
    );
    Ok(())
}

fn auth_prompt_default(existing_env: Option<&str>, existing_key: Option<&str>) -> String {
    if let Some(env_name) = existing_env.filter(|s| !s.trim().is_empty()) {
        if looks_like_literal_secret(env_name) {
            return "<saved inline key>".to_string();
        }
        return env_name.to_string();
    }
    if existing_key.is_some_and(|s| !s.trim().is_empty()) {
        return "<saved inline key>".to_string();
    }
    String::new()
}

/// Classify user input at the API key prompt into `(api_key, api_key_env)`.
/// - `"none"` / empty -> `(None, None)`
/// - `"<saved inline key>"` -> preserves previously saved inline key (or migrates a mis-saved secret in `api_key_env`)
/// - Literal secret (e.g. `sk-...`) -> `(Some(secret), None)`
/// - Valid POSIX env var name (e.g. `OPENAI_API_KEY`) -> `(None, Some(env_var))`
pub fn classify_auth_input(
    input: &str,
    existing_key: Option<&str>,
    existing_env: Option<&str>,
) -> (Option<String>, Option<String>) {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return (None, None);
    }
    if trimmed == "<saved inline key>" {
        let key = existing_key.map(ToString::to_string).or_else(|| {
            existing_env
                .filter(|s| looks_like_literal_secret(s))
                .map(ToString::to_string)
        });
        return (key, None);
    }
    if looks_like_literal_secret(trimmed) {
        let stripped = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
            .unwrap_or(trimmed)
            .trim();
        (Some(stripped.to_string()), None)
    } else {
        (None, Some(trimmed.to_string()))
    }
}

fn prompt_line(label: &str, default: &str) -> io::Result<String> {
    if default.is_empty() {
        print!("{label}: ");
    } else {
        print!("{label} [{default}]: ");
    }
    io::stdout().flush()?;
    let mut input = String::new();
    let bytes = io::stdin().read_line(&mut input)?;
    if bytes == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "aborted onboarding on EOF (no changes written)",
        ));
    }
    let trimmed = input.trim();
    if trimmed.is_empty() {
        Ok(default.to_string())
    } else {
        Ok(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn classify_auth_routes_env_vars_and_literal_keys_cleanly() {
        assert_eq!(
            classify_auth_input("OPENAI_API_KEY", None, None),
            (None, Some("OPENAI_API_KEY".into()))
        );
        assert_eq!(
            classify_auth_input("sk-abc123xyz", None, None),
            (Some("sk-abc123xyz".into()), None)
        );
        assert_eq!(
            classify_auth_input("Bearer sk-abc123xyz", None, None),
            (Some("sk-abc123xyz".into()), None)
        );
        assert_eq!(
            classify_auth_input("none", Some("sk-old"), None),
            (None, None)
        );
        assert_eq!(
            classify_auth_input("<saved inline key>", None, Some("sk-migrated")),
            (Some("sk-migrated".into()), None)
        );
    }

    #[test]
    fn run_init_refuses_to_clobber_malformed_existing_config() {
        let dir = tempfile::TempDir::new().unwrap();
        let broken = dir.path().join("config.toml");
        fs::write(&broken, "[asr\napi_key = \"sk-keep-me\"\n").unwrap();
        let err = run_init(Some(&broken), false).unwrap_err();
        assert!(
            err.to_string()
                .contains("Refusing to overwrite malformed config"),
            "unexpected err: {err}"
        );
        assert!(
            fs::read_to_string(&broken).unwrap().contains("sk-keep-me"),
            "malformed config must not be overwritten"
        );
    }
}
