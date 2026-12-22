# Connect your servers

For typed captures, connect a language model. To speak instead, add a speech-to-text server.

[Text only](#text-only-setup) · [Tested setup](#the-tested-setup) · [Presets](#presets-in-taskvoice-init) · [Ollama](#ollama-for-both-roles) · [Local servers](#separate-local-servers) · [OpenAI](#openai) · [API keys](#where-api-keys-go)

## What each server does

| Server | What it receives | OpenAI-compatible endpoint |
| --- | --- | --- |
| Speech-to-text (ASR) | Your audio and any language or vocabulary hints | `/audio/transcriptions` |
| Language model (LLM) | Text and relevant project context to suggest changes, answer questions or summarize | `/chat/completions` |

You can use one server for both roles or choose different providers. [Check what leaves your machine](privacy.md#what-leaves-your-machine) before sending a capture. [Direct commands](daily-use.md#quick-commands-no-ai-needed) need neither server.

## Text-only setup

> **If you’re changing servers**, editing `base_url` alone keeps existing credentials. Before making a request, remove or replace `api_key` and `api_key_env` for that server and [check environment overrides](configuration.md#api-keys).

1. Open or [create your config file](configuration.md#create-or-edit-the-file). If it already has an `[llm]` section, edit that section in place.

2. Set the server’s [base URL](#what-base_url-means) and model. Replace `YOUR_SERVER` with the host and optional port, and `LLM_MODEL` with the model ID your server lists.

   ```toml
   [llm]
   base_url = "https://YOUR_SERVER/v1"
   model = "LLM_MODEL"
   ```

3. Optional: if the server needs a key, [configure the credential](#where-api-keys-go) before testing.

4. In a terminal, try a short sentence in a project you can share with the server.

   ```bash
   taskvoice text "Email the reviewers by Friday."
   ```

5. Look for a task with a due date in [Review](capture.md#the-review-screen). To leave without saving, press <kbd>Esc</kbd>, wait for the discard prompt and press <kbd>Esc</kbd> again. If taskvoice shows a warning and uses your original sentence, [check the model’s JSON](#reasoning-models-and-json).

For voice capture, use the [setup wizard](getting-started.md#run-the-setup-wizard) with one of the configurations below. With only `[llm]` set up, `taskvoice doctor` checks the language model and marks speech-to-text as not set up, without failing.

## The tested setup

The project has tested `taskvoice doctor` with both models on a single self-hosted endpoint that requires an API key.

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

Replace `YOUR_SERVER` with your host and optional port. Set [`SERVER_API_KEY`](#where-api-keys-go) in your environment. Use the model IDs exactly as your server lists them.

In `taskvoice init`, choosing "The language model's server" for speech-to-text reuses the language model's address and key. On a rerun, <kbd>Enter</kbd> keeps the shown key and `none` clears it.

## Presets in taskvoice init

`taskvoice init` offers these providers next to the servers it finds on this computer. A preset fills in the address, a suggested model and, for cloud providers, the environment variable their own tools read the key from. It sets only fields its provider documents. **None of these presets has been tested by the project with the real service**; the models and fields were checked against each provider's documentation in December 2026.

| Preset | Address | Language model | Speech-to-text | Also sets | Source |
| --- | --- | --- | --- | --- | --- |
| Ollama | `http://127.0.0.1:11434/v1` | `qwen3:8b` | `gemma4:e2b` | `reasoning_effort = "none"` | [OpenAI compatibility](https://docs.ollama.com/api/openai-compatibility), [audio](https://docs.ollama.com/capabilities/audio) |
| LM Studio | `http://127.0.0.1:1234/v1` | `qwen/qwen3-8b` | — (no transcription endpoint) | | [OpenAI compatibility](https://lmstudio.ai/docs/developer/openai-compat) |
| llama.cpp server | `http://127.0.0.1:9931/v1` | `qwen3` | — | | [server README](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md) |
| speaches | `http://127.0.0.1:8000/v1` | — | `Systran/faster-whisper-small` | | [speaches.ai](https://speaches.ai/) |
| OpenAI | `https://api.openai.com/v1` | `gpt-6-luna` | `gpt-transcribe` | `reasoning_effort = "none"`, key `OPENAI_API_KEY` | [models](https://developers.openai.com/api/docs/models/gpt-6-luna), [speech to text](https://developers.openai.com/api/docs/guides/speech-to-text) |
| Groq | `https://api.groq.com/openai/v1` | `openai/gpt-oss-20b` | `whisper-large-v3-turbo` | key `GROQ_API_KEY` | [speech to text](https://console.groq.com/docs/speech-to-text) |
| Mistral | `https://api.mistral.ai/v1` | `mistral-small-latest` | `voxtral-mini-transcribe-3` | key `MISTRAL_API_KEY` | [audio](https://docs.mistral.ai/capabilities/audio/) |

- llama-server now listens on port 9931 by default; older builds and some Docker images use 8080. The wizard looks for a running server on both.
- OpenAI's `gpt-transcribe` takes `languages` instead of `language`, so the wizard leaves the language hint blank for it. OpenAI's older chat models (`gpt-4.1`, `gpt-4o` families) shut down on 2027-01-14 and its older transcription models (`whisper-1`, `gpt-4o-transcribe`, `gpt-4o-mini-transcribe`) on 2027-02-26 ([deprecations](https://developers.openai.com/api/docs/deprecations)).
- Not every server accepts `chat_template_kwargs` (`disable_thinking = true`) or `reasoning_effort = "none"`. Choosing a cloud preset turns `disable_thinking` off; set either field only if your server documents it.
- Whether Mistral's transcription accepts `language` is not confirmed; leave the hint blank if it is refused.

## Ollama for both roles

One Ollama server can run both the language model and speech-to-text. **Not tested by the project**; this follows Ollama's documentation.

1. Pull a chat model and an audio-capable model.

   ```bash
   ollama pull qwen3:8b
   ollama pull gemma4:e2b
   ```

2. Run `taskvoice init`, choose voice, pick Ollama for the language model (it appears as found when it runs) and "The language model's server" for speech-to-text, then choose `gemma4:e2b` from the list. Or set it directly:

   ```toml
   [llm]
   base_url = "http://127.0.0.1:11434/v1"
   model = "qwen3:8b"
   reasoning_effort = "none"

   [asr]
   base_url = "http://127.0.0.1:11434/v1"
   model = "gemma4:e2b"
   ```

3. Check both without the microphone: `taskvoice doctor --skip-mic`.

Ollama documents WAV input, which is what taskvoice sends, and a limit of about 30 seconds per piece of audio for current models; how longer recordings fare is untested.

## Separate local servers

Check the endpoints and model support in your server’s documentation. For example, these projects document compatible endpoints, but the project has not tested these configurations.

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

- Replace `ASR_PORT` and `LLM_PORT` with the ports your servers listen on. Use the model names they serve for `ASR_MODEL` and `LLM_MODEL`.
- If the local server needs no key, remove any old [credentials and environment overrides](configuration.md#api-keys) before sending a request.
- Use `http://` for a server that does not use TLS.
- Without a config file, taskvoice expects local servers at `http://127.0.0.1:8081/v1` (speech-to-text) and `http://127.0.0.1:8080/v1` (LLM). `taskvoice config example` prints all defaults.

## OpenAI

> **Cloud service.** This configuration sends audio, text and task context to OpenAI. The project has not tested it. Check the [current models](https://developers.openai.com/api/docs/models) and [deprecations](https://developers.openai.com/api/docs/deprecations) before choosing IDs.

1. Choose `ASR_MODEL` for [file transcription](https://developers.openai.com/api/docs/guides/speech-to-text) and `LLM_MODEL` for [Chat Completions](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create). The chat model must accept `temperature` and return JSON when prompted. Leave `asr.language` unset for models such as `gpt-transcribe` that take `languages` instead, and send those with [`asr.extra_fields`](#server-options-without-a-setting).

2. Edit the corresponding sections of your config. Replace both model IDs and [clear any credentials from other servers](configuration.md#api-keys).

   ```toml
   [asr]
   base_url = "https://api.openai.com/v1"
   api_key_env = "OPENAI_API_KEY"
   model = "ASR_MODEL"

   [llm]
   base_url = "https://api.openai.com/v1"
   api_key_env = "OPENAI_API_KEY"
   model = "LLM_MODEL"
   ```

3. Set `OPENAI_API_KEY` in the environment where you run taskvoice. [Keep keys out of the config file](#where-api-keys-go).

4. Check both endpoints without starting the microphone.

   ```bash
   taskvoice doctor --skip-mic
   ```

## What base_url means

`base_url` is a prefix. taskvoice drops a trailing `/` and appends `/audio/transcriptions` (speech-to-text) or `/chat/completions` (LLM). Most servers put their OpenAI-compatible API under `/v1`, so the base URL usually ends in `/v1`. A query that a server needs, such as `?api-version=…`, stays at the end, after the appended path.

| `asr.base_url` | Request goes to |
| --- | --- |
| `https://YOUR_SERVER/v1` | `https://YOUR_SERVER/v1/audio/transcriptions` |
| `https://YOUR_SERVER/v1/` | `https://YOUR_SERVER/v1/audio/transcriptions` |
| `https://YOUR_SERVER` | `https://YOUR_SERVER/audio/transcriptions`, which fails on a server that expects `/v1` |
| `https://YOUR_SERVER/v1?api-version=1` | `https://YOUR_SERVER/v1/audio/transcriptions?api-version=1` |

`taskvoice init` only checks that the answer is an `http://` or `https://` URL with a host. `taskvoice doctor` checks that the server actually answers.

## Where API keys go

Set `api_key_env` in the relevant server section to the **name** of an environment variable that holds the key. A configured key is the only credential a request carries: a user name and password written into `base_url` are sent as Basic authentication only when no key is set. For example, to use `SERVER_API_KEY` with a language model, add the following line under `[llm]`.

```toml
api_key_env = "SERVER_API_KEY"
```

Export the key in the shell that will run taskvoice or load it from your secret manager. In Bash, you can enter it at a hidden prompt to keep it out of shell history.

```bash
read -r -s -p "Server key: " SERVER_API_KEY
export SERVER_API_KEY
```

For an unauthenticated local server, leave the key unset and check for overrides. See [API key lookup and hotkeys](configuration.md#api-keys).

## Reasoning models and JSON

- taskvoice asks for a JSON object in its prompt, so the server needs no special JSON mode.
- It ignores `<think>…</think>` blocks and Markdown code fences around the JSON.
- The `LLM + JSON` row of `taskvoice doctor` checks that the model follows the instruction.
- If a reply is still unusable after taskvoice asks the model to fix it, the capture keeps your words as a single task, with a warning ([Capture and review](capture.md)).

If the JSON check fails or captures are slow, try one of these changes in the existing `[llm]` section.

1. Turn thinking off. taskvoice then sends `chat_template_kwargs` with `enable_thinking` set to false, which llama.cpp's server, for example, passes to the model’s chat template.

   ```toml
   [llm]
   disable_thinking = true
   ```

2. Or send a reasoning effort, if the server and model support the `reasoning_effort` field.

   ```toml
   [llm]
   reasoning_effort = "none"
   ```

3. Or ask the server for JSON. `response_format = "json_object"` asks for any JSON object, and `"json_schema"` sends the shape of each reply, which llama.cpp, vLLM and OpenAI, among others, can enforce. taskvoice still checks every reply. `taskvoice doctor` shows whether the server follows the setting.

   ```toml
   [llm]
   response_format = "json_schema"
   ```

   With it on, structuring and meeting requests also carry `max_tokens`, set well above any reply the prompt can ask for (4,096 to 16,384 tokens), so a model that repeats itself stops early. A reply cut off at that bound is requested once more without it. A server that answers 400 or 422 is asked again without `max_tokens`, then without `response_format`, and taskvoice remembers that until the command ends. Some reasoning models think less well when the output is constrained, so it is off by default.

4. If none of this helps, try a different `llm.model`.

A slow model can also run into `llm.timeout_secs`. See [Troubleshooting](troubleshooting.md) for timeouts and slow captures.

## Language and vocabulary

- `asr.language` is a language hint such as `"en"` or `"de"`. Leave it unset to let the server detect the language. `taskvoice init` asks for it.
- `vocabulary` (at the top of the config file) lists names and jargon, for example `vocabulary = ["Taskwarrior", "LoRA"]`. taskvoice sends the terms to the speech-to-text server as a prompt and to the LLM. Some speech-to-text models ignore the prompt, and some servers refuse it: `asr.send_prompt = false` leaves it out.
- A repository can add its own terms. See [Per-repository settings](projects.md#per-repository-settings).
- `taskvoice spellings add LoRA` remembers a spelling for the current project only. See [Remember corrected spellings](capture.md#remember-corrected-spellings).
- Longer recordings automatically get more time. `asr.timeout_secs` sets the base timeout.

## Transcribe with a local command

Instead of a speech-to-text server, taskvoice can run a program on your computer, such as whisper.cpp's `whisper-cli`. Set `asr.command` in your own config file to the program and its arguments. taskvoice writes the audio to a private temporary file, replaces the argument `{file}` with its path, and takes what the program prints as the transcript.

```toml
[asr]
command = ["whisper-cli", "-m", "/path/to/ggml-base.bin", "-np", "-nt", "-f", "{file}"]
```

- The program runs without a shell, so pipes and `~` do not work. Write a small script for those.
- It gets the same time as a server request: `asr.timeout_secs`, plus more for long recordings. When the time runs out, or you cancel the capture, taskvoice ends it and every program it started.
- Its output may be at most 1 MiB. Its error output is discarded, and taskvoice reports only the exit status, so test the command in a terminal first. `taskvoice doctor` runs it on a short silent clip.
- The audio is a mono WAV file, at `audio.sample_rate` for recordings and 16 kHz for `--file` WAV files; other `--file` formats reach the program as they are. `asr.language`, the vocabulary and `[asr.extra_fields]` are not passed on: put a language option in the arguments.
- A repository's `.taskvoice.toml` and environment variables cannot set it. `taskvoice config get asr.command` shows only the program name.
- The flags above are whisper.cpp's documented ones (`-np` no other output, `-nt` no timestamps); the project has not tested this example.

## Server options without a setting

Some servers take options taskvoice has no setting for, such as a list of languages or sampling settings. Add them to `[asr.extra_fields]` (form fields of every transcription request) or `[llm.extra_body]` (top-level fields of every chat request) in your own config file.

```toml
[asr]
send_prompt = false                     # for a server that refuses `prompt`

[asr.extra_fields]
"languages[]" = ["en", "de"]            # OpenAI gpt-transcribe: sends languages[] twice
context_bias = ["Taskwarrior", "LoRA"]  # Mistral: words to favour

[llm.extra_body]
top_p = 0.9
```

- A list is sent as one form field per item. Quote a name that holds brackets.
- A field taskvoice sends itself wins: the model, the file or messages, and `stream` are never replaced, and `language`, `prompt`, `temperature` or `reasoning_effort` from the table count only when taskvoice does not send them. Leave `asr.language` unset and turn `asr.send_prompt` off to send your own.
- A speech-to-text field takes text, a number, `true`/`false` or a list of them. A chat field takes any TOML value, including tables.
- `taskvoice config set asr.extra_fields.NAME VALUE` reads the value as TOML (`0.2`, `true`, `'["en", "de"]'`, `'"42"'` for text that looks like a number) and otherwise as text. `taskvoice config unset llm.extra_body.NAME` removes one field.
- The values may hold anything, so `taskvoice config get` shows only the field names, and warnings name the field without its value. A repository's `.taskvoice.toml` and environment variables cannot set these fields.
- The field names are those of each server's documentation. The examples above follow the OpenAI and Mistral pages of December 2026 and have not been tried against those services.

## Switch servers or models

1. Run `taskvoice init` again, or edit the file directly. The wizard asks before rewriting the file and drops its comments.
2. [Check the credentials](configuration.md#api-keys) before testing. A manual URL change keeps the old key settings. Environment overrides can also supply a key after the wizard clears one.
3. For voice, test both servers. For text only, [try a short sentence](#text-only-setup).

   ```bash
   taskvoice doctor
   ```

To try another model for a single run, set its environment variable. Replace `OTHER_MODEL` with a model your server serves.

```bash
TASKVOICE_LLM_MODEL=OTHER_MODEL taskvoice text "email the reviewers"
```

Other settings have matching variables too. The naming rule is in [Environment variables](configuration.md#environment-variables).

## If doctor fails

Each failing row has a next step under the table, with the command to run where one does it. If the JSON check fails, see [Reasoning models and JSON](#reasoning-models-and-json). For connection, authentication (401 or 403), not found (404), timeout and TLS errors, follow the fixes in [Troubleshooting](troubleshooting.md).

Next: [Getting started](getting-started.md) · [Troubleshooting](troubleshooting.md) · [Configuration](configuration.md)
