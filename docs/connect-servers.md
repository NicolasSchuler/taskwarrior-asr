# Connect your servers

For anyone setting up taskvoice or switching models: choose a speech-to-text server and an LLM server, point taskvoice at them, and check the connection with `taskvoice doctor`.

## What each server does

- **Speech-to-text (ASR) server:** turns your recording into text. taskvoice sends the audio to `BASE_URL/audio/transcriptions`, the OpenAI-compatible transcription endpoint.
- **LLM server:** turns that text into proposed tasks, findings and changes to existing tasks. It also answers `ask`, summarizes meetings and writes `digest --summarize`. taskvoice sends requests to `BASE_URL/chat/completions`, the OpenAI-compatible chat endpoint.

Both can live on one server, in a cloud API, or on two separate local servers. `taskvoice text` skips the speech-to-text server, and commands such as `add`, `note`, `done` and `today` need neither (see [Daily commands](daily-use.md)).

You enter the values below in `taskvoice init`, or write them into the config file yourself (see [Configuration](configuration.md)).

## The tested setup

One self-hosted OpenAI-compatible server hosts both models on the same base URL and requires an API key. `taskvoice doctor` passes against it.

| Role | Model |
| --- | --- |
| Speech-to-text | `cohere-transcribe-2.0` |
| LLM | `nanbeige4.3-3b`, a small 3B model |

```toml
[asr]
base_url = "https://YOUR_SERVER/v1"
api_key_env = "SERVER_API_KEY"
model = "cohere-transcribe-2.0"

[llm]
base_url = "https://YOUR_SERVER/v1"
api_key_env = "SERVER_API_KEY"
model = "nanbeige4.3-3b"
```

- `YOUR_SERVER` is your server's host name, plus `:PORT` if it does not use the default port.
- `SERVER_API_KEY` is the name of an environment variable you choose; export your key in it (see [Where API keys go](#where-api-keys-go)).
- Use the model IDs exactly as your server lists them.

In `taskvoice init`, give the same base URL for both servers: the wizard then offers the speech-to-text key as the LLM's default (when the LLM has no key yet). On a rerun, pressing <kbd>Enter</kbd> keeps the shown key, and typing `none` clears it.

## OpenAI

This uses OpenAI's cloud API for both servers. It is not the tested setup.

1. Put this in your config file, or give the same answers in `taskvoice init`.

   ```toml
   [asr]
   base_url = "https://api.openai.com/v1"
   api_key_env = "OPENAI_API_KEY"
   model = "gpt-4o-mini-transcribe"

   [llm]
   base_url = "https://api.openai.com/v1"
   api_key_env = "OPENAI_API_KEY"
   model = "gpt-4o-mini"
   ```

2. Export your key in your shell profile. Replace `YOUR_OPENAI_KEY` with your key.

   ```bash
   export OPENAI_API_KEY="YOUR_OPENAI_KEY"
   ```

3. Check the connection.

   ```bash
   taskvoice doctor
   ```

Before you rely on this recipe:

- As of December 2026, OpenAI lists both models as deprecated: `gpt-4o-mini` shuts down on January 14, 2027, and `gpt-4o-mini-transcribe` on February 26, 2027. OpenAI's [deprecations page](https://developers.openai.com/api/docs/deprecations) names the replacements; put their IDs in `model`.
- taskvoice sends a `temperature` parameter with every chat request. For newer OpenAI reasoning models that reject `temperature` when reasoning is enabled, set `llm.reasoning_effort = "none"` (or pick a model that accepts `temperature`).
- OpenAI's recommended transcription model, `gpt-transcribe`, takes a `languages` field instead of the `language` field taskvoice sends. If you use it, leave `asr.language` unset.
- None of these models has been tested with taskvoice.
- With a cloud API, your audio and transcripts leave your computer; see [Privacy and your data](privacy.md).

## Separate local servers

Any software that serves the two endpoints should work. These are examples whose official documentation lists the endpoints; neither is the tested setup:

- [vLLM](https://docs.vllm.ai/en/latest/serving/online_serving/) serves `/v1/chat/completions` and, for speech-recognition models, `/v1/audio/transcriptions`.
- [llama.cpp's `llama-server`](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md) serves `/v1/chat/completions`, so it covers the LLM only.

```toml
[asr]
base_url = "http://127.0.0.1:ASR_PORT/v1"
model = "ASR_MODEL"

[llm]
base_url = "http://127.0.0.1:LLM_PORT/v1"
model = "LLM_MODEL"
```

- `ASR_PORT` and `LLM_PORT` are the ports your servers listen on; `ASR_MODEL` and `LLM_MODEL` are the model names they serve.
- Without `api_key_env`, `api_key`, or `TASKVOICE_ASR_API_KEY` / `TASKVOICE_LLM_API_KEY` in your environment, requests are sent without authentication. Unset those environment variables if you previously exported them for a cloud provider.
- Use `http://` for a server that does not use TLS.
- Without a config file, taskvoice expects local servers at `http://127.0.0.1:8081/v1` (speech-to-text) and `http://127.0.0.1:8080/v1` (LLM). All defaults are in [config.example.toml](../config.example.toml).

## What base_url means

`base_url` is a prefix. taskvoice drops a trailing `/` and appends `/audio/transcriptions` (speech-to-text) or `/chat/completions` (LLM). Most servers put their OpenAI-compatible API under `/v1`, so the base URL usually ends in `/v1`.

| `asr.base_url` | Request goes to |
| --- | --- |
| `https://YOUR_SERVER/v1` | `https://YOUR_SERVER/v1/audio/transcriptions` |
| `https://YOUR_SERVER/v1/` | `https://YOUR_SERVER/v1/audio/transcriptions` |
| `https://YOUR_SERVER` | `https://YOUR_SERVER/audio/transcriptions`, which fails on a server that expects `/v1` |

`taskvoice init` only checks that the answer is an `http://` or `https://` URL with a host. `taskvoice doctor` checks that the server actually answers.

## Where API keys go

Prefer `api_key_env`: it names an environment variable that holds the key, so the key stays out of the config file. With no key configured, requests are sent without authentication, which suits most local servers. The full lookup order, what `taskvoice init` stores and what hotkey daemons need are in [API keys](configuration.md#api-keys).

## Reasoning models and JSON

- taskvoice asks for a JSON object in its prompt, so the server needs no special JSON mode.
- It ignores `<think>…</think>` blocks and Markdown code fences around the JSON.
- The `LLM + JSON` row of `taskvoice doctor` checks that the model follows the instruction.
- If a reply is still unusable after taskvoice asks the model to fix it, the capture keeps your words as a single task, with a warning ([Capture and review](capture.md)).

If the JSON check fails or captures are slow:

1. Turn thinking off. taskvoice then sends `chat_template_kwargs` with `enable_thinking` set to false, which llama.cpp's server, for example, passes to the model's chat template:

   ```toml
   [llm]
   disable_thinking = true
   ```

2. Or send a reasoning effort, for servers and models that accept the `reasoning_effort` field:

   ```toml
   [llm]
   reasoning_effort = "none"
   ```

3. If neither helps, try a different `llm.model`.

A slow model can also run into `llm.timeout_secs`; see [Troubleshooting](troubleshooting.md) for timeouts and slow captures.

## Language and vocabulary

- `asr.language` is a language hint such as `"en"` or `"de"`. Leave it unset to let the server detect the language. `taskvoice init` asks for it.
- `vocabulary` (at the top of the config file) lists names and jargon, for example `vocabulary = ["Taskwarrior", "LoRA"]`. taskvoice sends the terms to the speech-to-text server as a prompt and to the LLM; whether the speech-to-text model uses the prompt depends on the model.
- A repository can add its own terms; see [Per-repository settings](projects.md#per-repository-settings).
- Longer recordings automatically get more time; `asr.timeout_secs` sets the base timeout.

## Switch servers or models

1. Edit the config file, or run `taskvoice init` again (it asks before rewriting the file and drops its comments).
2. Check the connection.

   ```bash
   taskvoice doctor
   ```

To try another model for a single run, set its environment variable. Replace `OTHER_MODEL` with a model your server serves:

```bash
TASKVOICE_LLM_MODEL=OTHER_MODEL taskvoice text "email the reviewers"
```

Other settings have matching variables too; the naming rule is in [Environment variables](configuration.md#environment-variables).

## If doctor fails

Each failing row says what to change. If the JSON check fails, see [Reasoning models and JSON](#reasoning-models-and-json). For connection, authentication (401 or 403), not found (404), timeout and TLS errors, follow the fixes in [Troubleshooting](troubleshooting.md).

Next: [Getting started](getting-started.md) · [Troubleshooting](troubleshooting.md) · [Configuration](configuration.md)
