//! What usually fixes a failed call to the language model or the speech server, in one sentence:
//! the failure screen and Review show it under the problem, and the binary prints it as the
//! `hint:` of an error. Never a key or anything a server sent.

use crate::asr::AsrError;
use crate::config::{LlmConfig, ResponseFormat};
use crate::http::ConnectFailure;
use crate::llm::LlmError;

/// What is known about the setup a call failed in.
#[derive(Debug, Clone, Copy, Default)]
pub struct Setup<'a> {
    /// Nobody set up this server: a failed connection went to the built-in local address.
    pub not_set_up: bool,
    /// The language model's settings, where the caller has them.
    pub llm: Option<&'a LlmConfig>,
}

/// What to do about a language model failure.
pub fn llm_advice(error: &LlmError, setup: Setup<'_>) -> String {
    match error {
        LlmError::Unauthorized { .. } => api_key_advice(),
        LlmError::NotFound { .. } => "Check `llm.base_url` (it usually ends in `/v1`) and \
             `llm.model` with `taskvoice config edit`."
            .into(),
        LlmError::Timeout { timeout_secs, .. } => late_reply_advice(*timeout_secs, setup.llm),
        LlmError::ConnectionFailed { failure, .. } => connect_advice(*failure, "llm", setup),
        LlmError::InvalidSchema(_) => unusable_reply_advice(setup.llm),
        LlmError::HttpStatus { status: 429, .. } => "Wait a minute, then try again.".into(),
        LlmError::HttpStatus { .. } | LlmError::Interrupted { .. } => {
            "Try again. `taskvoice doctor` checks the server.".into()
        }
        LlmError::NothingToSave => {
            "Say what to do or remember, such as “send the draft on Friday”.".into()
        }
    }
}

/// What went wrong with the language model and what to do about it, for a screen that shows both:
/// without a setup the address nobody chose says nothing, so the missing setup is the problem.
pub(crate) fn llm_problem_and_advice(error: &LlmError, setup: Setup<'_>) -> (String, String) {
    let advice = llm_advice(error, setup);
    match advice.strip_prefix(NO_MODEL_SET_UP) {
        Some(fix) => (
            NO_MODEL_SET_UP.trim_end_matches('.').to_string(),
            fix.trim_start().to_string(),
        ),
        None => (error.summary(), advice),
    }
}

/// How the advice starts when the built-in address was tried because no other is set.
const NO_MODEL_SET_UP: &str = "No language model is set up yet.";

/// What to do about a speech server failure, or `None` when the error says it itself.
pub fn asr_advice(error: &AsrError, setup: Setup<'_>) -> Option<String> {
    Some(match error {
        AsrError::Unauthorized { .. } => api_key_advice(),
        AsrError::NotFound { .. } => "Check `asr.base_url` (it usually ends in `/v1`) and \
             `asr.model` with `taskvoice config edit`."
            .into(),
        AsrError::Timeout { .. } => "Try the saved recording again with `taskvoice inbox`, or \
             raise `asr.timeout_secs` (long recordings already get more time)."
            .into(),
        AsrError::ConnectionFailed { failure, .. } => connect_advice(*failure, "asr", setup),
        AsrError::Command { .. } => "Run `asr.command` in a terminal with a WAV file in place of \
             {file} to see its own messages, then `taskvoice inbox` to try the recording again."
            .into(),
        _ => return None,
    })
}

fn api_key_advice() -> String {
    "Check the API key: `taskvoice init` asks for it again.".into()
}

fn connect_advice(failure: ConnectFailure, section: &str, setup: Setup<'_>) -> String {
    let server = match section {
        "asr" => "speech server",
        _ => "language model",
    };
    if setup.not_set_up && failure != ConnectFailure::InvalidAddress {
        return format!(
            "No {server} is set up yet. Set one up with `taskvoice init`, or save a task without \
             one: `taskvoice add \"…\"`."
        );
    }
    match failure {
        ConnectFailure::InvalidAddress => format!(
            "Give `{section}.base_url` a whole address: `taskvoice config set \
             {section}.base_url http://127.0.0.1:8080/v1`."
        ),
        ConnectFailure::Refused { local: true } => format!(
            "Start the {server} on this computer. `taskvoice doctor` shows what is missing."
        ),
        ConnectFailure::Refused { local: false } => format!(
            "Check that the server runs, and the host and port in `{section}.base_url`. \
             `taskvoice doctor` tests both servers."
        ),
        ConnectFailure::NameResolution => {
            format!("Check your network, and the host name in `{section}.base_url` for typos.")
        }
        ConnectFailure::Tls => format!(
            "Use `http://` in `{section}.base_url` if the server has no TLS; otherwise check its \
             certificate."
        ),
        ConnectFailure::TimedOut => {
            format!("Check your network, VPN and firewall, and `{section}.base_url`.")
        }
        ConnectFailure::Other => "`taskvoice doctor` checks both servers.".into(),
    }
}

/// A model that thinks first answers late; anything else needs more time or a faster model.
fn late_reply_advice(timeout_secs: u64, llm: Option<&LlmConfig>) -> String {
    match llm {
        Some(llm) if !llm.disable_thinking => format!(
            "A reasoning model answers sooner with `llm.disable_thinking = true`. Or raise \
             `llm.timeout_secs` (now {timeout_secs})."
        ),
        _ => format!(
            "Raise `llm.timeout_secs` (now {timeout_secs}; `meeting.llm_timeout_secs` for \
             meetings), or try a faster `llm.model`."
        ),
    }
}

/// The settings that usually make replies usable, as far as they are not set yet.
fn unusable_reply_advice(llm: Option<&LlmConfig>) -> String {
    let mut settings = Vec::new();
    if llm.is_none_or(|llm| llm.response_format != ResponseFormat::JsonSchema) {
        settings.push("`llm.response_format = \"json_schema\"`");
    }
    if llm.is_none_or(|llm| !llm.disable_thinking) {
        settings.push("`llm.disable_thinking = true`");
    }
    if settings.is_empty() {
        "Try again, or try another `llm.model`: `taskvoice doctor` checks its replies.".into()
    } else {
        format!(
            "Try again. If it keeps happening, set {} with `taskvoice config edit`.",
            settings.join(" and ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(local: bool) -> LlmError {
        LlmError::ConnectionFailed {
            url: "http://127.0.0.1:9/v1/chat/completions".into(),
            failure: ConnectFailure::Refused { local },
            details: "details".into(),
            attempts: 3,
        }
    }

    #[test]
    fn an_unusable_reply_names_the_settings_not_yet_set() {
        let unusable = LlmError::InvalidSchema("no JSON found".into());
        let mut llm = LlmConfig::default();
        let advice = |llm: &LlmConfig| {
            let setup = Setup {
                llm: Some(llm),
                ..Setup::default()
            };
            llm_advice(&unusable, setup)
        };
        let text = advice(&llm);
        assert!(
            text.contains("llm.response_format = \"json_schema\""),
            "{text}"
        );
        assert!(text.contains("llm.disable_thinking = true"), "{text}");

        llm.response_format = ResponseFormat::JsonSchema;
        let text = advice(&llm);
        assert!(!text.contains("response_format"), "{text}");
        assert!(text.contains("llm.disable_thinking = true"), "{text}");

        llm.disable_thinking = true;
        let text = advice(&llm);
        assert!(text.contains("try another `llm.model`"), "{text}");
    }

    /// Without a setup, a screen names that as the problem and not an address nobody chose.
    #[test]
    fn a_missing_setup_is_the_problem_and_not_the_address() {
        let nobody_chose = Setup {
            not_set_up: true,
            ..Setup::default()
        };
        let (problem, advice) = llm_problem_and_advice(&refused(true), nobody_chose);
        assert_eq!(problem, "No language model is set up yet");
        assert!(
            advice.starts_with("Set one up with `taskvoice init`"),
            "{advice}"
        );
        let (problem, advice) = llm_problem_and_advice(&refused(true), Setup::default());
        assert!(problem.contains("not reachable (127.0.0.1:9"), "{problem}");
        assert!(advice.starts_with("Start the language model"), "{advice}");
    }

    #[test]
    fn a_timeout_suggests_thinking_off_then_more_time() {
        let late = LlmError::Timeout {
            url: "http://127.0.0.1:9/v1/chat/completions".into(),
            timeout_secs: 30,
        };
        let mut llm = LlmConfig::default();
        let advice = |llm: &LlmConfig| {
            let setup = Setup {
                llm: Some(llm),
                ..Setup::default()
            };
            llm_advice(&late, setup)
        };
        let text = advice(&llm);
        assert!(text.contains("llm.disable_thinking = true"), "{text}");
        assert!(text.contains("(now 30)"), "{text}");
        assert!(!text.contains("127.0.0.1"), "{text}");
        llm.disable_thinking = true;
        assert!(advice(&llm).starts_with("Raise `llm.timeout_secs`"));
    }

    #[test]
    fn without_a_server_set_up_the_advice_is_to_set_one_up_or_add_by_hand() {
        let setup = Setup {
            not_set_up: true,
            llm: None,
        };
        let text = llm_advice(&refused(true), setup);
        assert!(text.contains("No language model is set up yet"), "{text}");
        assert!(text.contains("taskvoice init"), "{text}");
        assert!(text.contains("taskvoice add"), "{text}");
        let text = llm_advice(&refused(true), Setup::default());
        assert!(text.contains("Start the language model"), "{text}");
    }
}
