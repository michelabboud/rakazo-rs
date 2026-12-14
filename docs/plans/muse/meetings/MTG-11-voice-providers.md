# MTG-11 · Voice providers: speaking, listening, voice lists

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-2 (addresses and transport for the member's own server) |
| Grade | **B** (a key goes to an address a member typed in only through MOD-2; review that part deeply) |
| Size | no procedure; 8 providers; about 1,300 new lines |
| Files you may create or edit | create `crates/adapters/src/voice/{mod.rs,http.rs,pcm_wav.rs,elevenlabs.rs,openai.rs,cartesia.rs,fish.rs,xai.rs,openrouter.rs,compatible.rs,macos.rs}`, `crates/adapters/tests/voice_providers_live.rs`; edit `crates/adapters/src/voice_providers.rs` only where a rule below differs |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod voice;` |

**H** = `packages/adapters/src/voice/voice-http.ts`, **O** = `packages/adapters/src/providers/voice/openai-compatible/openai-compatible-voice.ts`, **R** = `packages/adapters/src/providers/voice/openrouter/openrouter-voice.ts`, **E**, **C**, **F**, **X**, **A**, **M** = the files of ElevenLabs, Cartesia, Fish Audio, xAI, OpenAI, macOS in the same folder tree (`elevenlabs/elevenlabs-voice.ts`, `cartesia/cartesia-voice.ts`, `fish-audio/fish-audio-voice.ts`, `xai/xai-voice.ts`, `openai/openai-voice.ts`, `macos/macos-voice.ts`).

## Scope

One working client for each voice provider behind one trait: check a key, list voices, list speech models, speak, transcribe. The WAV wrapper.

Not in it: stored connections (MTG-12), costs and consent (MTG-13), live audio sessions (MTG-17).

## Today in Rust

`crates/adapters/src/voice_providers.rs` is used by nothing. Keep and use: the request builders of all providers, `voice_http_error`, `voice_error_detail`, `voice_account_issue`, `speech_upload_name`, `voice_language_hint`, `is_speech_model_id`, `strip_fish_asr_tags`, `parse_say_voices`, `OpenAiCompatibleVoiceSecret`, `voice_provider_definition`, `list_voice_catalog`, `ScriptedVoiceProvider`.
Missing or different: `execute_spec` reads a whole body before it checks the size, and puts the client library's error text in the message; only ElevenLabs and OpenAI can be called; voice lists, usage, request ids, second attempts and the WAV wrapper do not exist; the type of the clip is always MP3; errors are plain strings.

## Tables

None.

## Types

`trait VoiceProvider` (boxed futures, object safe): `verify`, `list_voices(key, {language, model})`, `list_models(key)` (default: none), `synthesize`, `transcribe` (default: not supported). `enum VoiceError { Account{code: Option<VoiceAccountErrorCode>, message}, Unavailable{reason}, Refused{status, reason: Option<String>, message}, TooLarge, Aborted, Failed{message} }`. `SpeechClip { bytes, mime_type, voice_id: Option, provider_request_id: Option }`. `Transcript { text, usage: Option<VoiceUsage>, provider_request_id: Option }`.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| V1 | Limits while reading, with the declared length checked first: audio `MAX_VOICE_AUDIO_BYTES` (`packages/core/src`, take the value), JSON 1 MiB. Too large: "Voice response is too large.". | H:13-44 |
| V2 | Deadlines: check and lists 20 s, speaking and transcribing 60 s, the member's own server's list 15 s; the caller's abort always ends the call. | E:51, 69, 106; O:44-47 |
| V3 | Error classes of a failed answer: an account issue, 401 and 403 → `Account`; 500 and above → `Unavailable` "The voice service is not responding. Try again in a moment."; else `Refused`. The reason is kept only when it matches `^[\w.-]{1,64}$`. | H:171-236 |
| V4 | `verify`: 2xx ok; a refusal gives text and code; no connection: "Couldn't reach <name> to check that key. Check your connection.". | H:127-129, 243-270 |
| V5 | An answer with success but invalid JSON: "Voice provider returned invalid JSON."; unreadable: "Voice provider response could not be read.". | H:66-85 |
| V6 | ElevenLabs: voices with id, name ("Voice"), description from accent and description joined by ` · `; entries without id left out; a speech model may be chosen. | E:48-85 |
| V7 | Cartesia: pages of 100, at most 20 pages; the next cursor is `next_page`, else the last id, only while `has_more` is true. Two shapes of the list. No transcription. | C:22-77, 106-128 |
| V8 | Fish Audio: own voices (20 pages) and public ones (page limits and concurrency F:20-32) at the same time, own first, each id once; removed and failed ones left out; language filter only on public ones. The first error ends both. | F:63-94, 151-223, 360-390 |
| V9 | Fish Audio speech model: the connection's, else `FISH_TTS_MODEL`, else `s2.1-pro`; transcription `FISH_ASR_MODEL`, else `transcribe-1-pro`. An invalid variable is ignored with one warning. The model is a request header. | F:96-148, 229-277 |
| V10 | Fish Audio errors: text without the key, white space joined, at most 500 characters; a body that is not JSON is logged, not shown. | F:279-358 |
| V11 | xAI: voices sorted by label; speech with language `auto`; in the transcription form the file comes **last**; usage in seconds from `duration`. 400 with an invalid key counts as 401, 403 about credit as 402. | X:63-158 |
| V12 | OpenAI: the fixed 13 voices. `whisper-1` with `verbose_json`. Usage from `usage` (tokens or seconds) or `duration`, with the token details when present. Language only with 2 letters. Request id from `x-request-id`. | A:28-46, 71-158 |
| V13 | OpenRouter: models `output_modalities=speech`, at most 500, sorted by label; voices of the chosen model; usage only when seconds are given. | R:47-109, 163-195 |
| V14 | OpenRouter speech: MP3 first. Only a 400 whose text names the format is repeated once as PCM. PCM becomes WAV by the rate and channels of the content type; without them "This speech model did not say how its audio is encoded."; other types "This speech model returned audio that can't be played.". Request id from `x-generation-id`, else `x-request-id`. | R:39, 111-161; `packages/adapters/src/voice/pcm-wav.ts:9-51` |
| V15 | Own server, stored settings: base address normalized with `/v1`; the address policy and the https rule come from MOD-2; a separate transcription server has its own key, and the main key is **never** sent to it. Address errors of it start with "Transcription server URL: ". | O:78-83, 102-149 |
| V16 | Own server, editing: a blank key or model keeps the old value only when the address is the same; an omitted transcription server keeps the old one, an empty one removes it. | O:94-101, 117-136, 150-168 |
| V17 | Keys: visible ASCII only, "That API key has characters a key cannot contain."; model ids at most 200 characters of `[\w.:/@+-]`, "Speech model id is not valid." / "Transcription model id is not valid.". | O:43-50, 85-92, 137-141 |
| V18 | Own server, check: `GET models`; 404 or 405 → `GET audio/voices`. No connection: "Couldn't reach the speech server at <origin>.". | O:444-479 |
| V19 | Own server, voices: three list shapes, at most 500, ids up to 120, names 120 without control characters, `af_heart` first, Kokoro ids with language and gender. A server without a list: the Kokoro or OpenAI names. A refused address is an error, not "no list". | O:319-404, 481-503 |
| V20 | Own server, speech: the Kokoro language code from the voice id; refused by name → once without it. A voice refused with 400 or 422 and a hint at other voices → the first one, once; the clip then carries that voice id. Only MP3 is accepted. | O:258-317, 505-555, 608-628 |
| V21 | Own server, transcription: the answer as JSON `text`, or plain text by content type; else "The speech server did not return a transcript.". | O:557-605 |
| V22 | Own server, errors: one line, at most 160 characters, with keys and the vocabulary blanked out. | O:51, 240-256 |
| V23 | Catalog order and entries as `voice_provider_definition`. `macos` only on macOS with `say`; `scripted` by its switch; the own server only when private or public servers are allowed. Unknown: "Unknown voice provider …". | `packages/adapters/src/voice/voice-factory.ts:7-33`; O:668-669 |
| V24 | macOS: arguments as a list, text on standard input, voice from the installed list ("That voice is not installed on this Mac."), list cached 10 minutes, temporary folder removed in every case. | M:20-32, 60-141 |
| V25 | Helpers for MTG-13: `deployment_model_supported`, `deployment_connection_supported`, `transcription_usage_unit`, `voice_endpoint`. | `voice-factory.ts:52-99` |

## Access

No stored data. Every call gets its key from the caller. Keys never appear in an error, a log line or a `Debug` output.

## Transactions and order

None. At most one repeated request per case (V14, V20); nothing else is repeated, because audio may be charged.

## Build steps

1. `http.rs`: one function that sends a `HttpRequestSpec` with deadline, size limit while reading, and V3. 2. `pcm_wav.rs`.
3. Providers one by one, each with its tests. 4. `compatible.rs` on MOD-2's client. 5. `create_voice_provider(id, options)`.

## Acceptance tests

All against a loopback server that records requests; take the cases of `packages/adapters/src/providers/voice/**/*.test.ts` and `packages/adapters/src/voice/*.test.ts` for each provider.

1. For every provider: address, headers, body of each request; the parsed result; order of form fields (V11).
2. Error table of V3: 400, 401 with each reason, 402, 403, 429 with and without credit text, 500, timeout, abort.
3. An endless audio body and a wrong content length end at the limit; memory stays bounded. (V1)
4. Fish Audio and Cartesia with many pages, a repeated page, an error in the middle. (V7, V8)
5. OpenRouter: MP3 refused; another 400; PCM without rate; PCM to WAV byte for byte. (V14)
6. Own server: every case of `openai-compatible-voice.test.ts`; the main key never reaches the second server; a server that answers with a redirect. (V15-V22)
7. Keys are searched for in all errors, logs and debug texts of the runs above.
8. Catalog for each combination of switches. (V23)

## Traps

- `localeCompare` sorts by language rules. Compare lowercase first, then the text; write down the difference.
- JavaScript counts UTF-16 units in `slice` and `length`. Cut on character borders and never above the TS limit.
- Response headers are read before the body.
- `voice_providers.rs` is close to 1,800 lines: add nothing large to it.

## Open points

- Providers change their endpoints. The plan follows the TS code; nothing was checked against a live service.
