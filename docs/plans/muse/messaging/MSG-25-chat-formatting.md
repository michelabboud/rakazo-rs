# MSG-25 · Formatting and splitting replies for each messenger

**Do not start before the owner has chosen the Markdown parser (see Open points).**

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | the decision; MSG-4 (parts in the queue), MSG-5 and MSG-6 (senders) |
| Grade | **B** (a lost or doubled piece of a reply goes to outside people). Deep review after the run |
| Size | no procedure; about 1,100 new lines without tests |
| Files you may create or edit | create `crates/adapters/src/messaging_format/{mod.rs,tree.rs,split.rs,telegram.rs,whatsapp.rs,slack.rs}`, `crates/adapters/tests/messaging_format.rs`; edit `crates/adapters/src/messaging_rest.rs` (only `split_outbound_body` and `OutboundSpec`), `crates/adapters/src/messaging_send/telegram.rs`, `…/whatsapp.rs` (use the rendered text) |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod messaging_format;` |

**M** = `packages/adapters/src/messaging/markdown-split.ts`. **V** = `packages/adapters/src/providers/messaging/`.

## Scope

A bot writes Markdown. Each messenger has its own formatting and its own longest message. This package turns a reply into parts that fit and that each read on their own, and renders each part for its platform.

Not in it: Linq (`split_linq_reply` works; MSG-6); Sendblue (no limit declared, body whole); the queue of the parts (MSG-4); the wording of replies (MSG-7, MSG-16, MSG-17); Photon (MSG-30).

## Today in Rust

- `messaging_rest.rs:760` `split_outbound_body` and `messaging_twa.rs:256` `split_utf16` cut by length, through links and code. Telegram and WhatsApp get the text with its Markdown signs.
- Every caller already goes through `split_outbound_body`; keep its name and signature.

## Tables

None.

## Behaviour

### Parts

| Id | Rule | TS file:line |
|---|---|---|
| F1 | A platform declares a limit and a function `sent(markdown) -> texts`: every text it might send for this part, its rendering and any fallback. A part fits if its Markdown and all these texts are at most the limit long, in UTF-16 units. | M:5-11, 147-149 |
| F2 | Blank body → no part. Whole body fits → one part, byte-equal to the body. | M:44-47 |
| F3 | Otherwise parse. Reference links and images become inline ones, definitions disappear; a list item or quote left empty by that disappears. A footnote reference becomes the text `[^label]`, a footnote definition a paragraph `[^label]: …` followed by its other blocks. | M:71-124 |
| F4 | Parts are filled from the front, as much as fits. Between blocks stands one empty line. A block that was not touched keeps its source text exactly; only a piece of a block, or one changed by F3, is written again. | M:151-173, 188-242 |
| F5 | A block that does not fit into the rest of a part moves to the next part whole if it fits one alone or if this part is at least half full. Otherwise it is cut inside. | M:214-226 |
| F6 | Each piece of a cut block keeps its shell: code fence with language, list, quote, emphasis, link. An ordered list goes on counting in the next piece. | M:195-199, 217-225 |
| F7 | Text is cut at a line break in the second half of what fits, else at a space there, else after the last whole character as people see it (a flag or a skin tone is one). Code is cut only between lines while it has any; that line break belongs to neither piece. | M:244-257, 301-313 |
| F8 | Something that fits no part even alone (a link with an address longer than a message) is sent as its Markdown source in plain text, which can be cut anywhere. | M:138-145, 227-233 |
| F9 | White space and line breaks at the cut are dropped on both sides. A part with nothing to show (blank, or only signs) is dropped. | M:273-280, 315-338 |
| F10 | Parsing fails or nests too deep: warn, and split the body as plain text. A reply never fails because of its formatting. | M:49-56 |
| F11 | Parts are made before they enter the queue, so a retry sends only the part that failed. | `packages/adapters/src/messaging/messaging-platforms.ts:158-166` |
| F12 | A reply under a name: `<name>: <text>`; if the platform takes Markdown and the text opens with a block other than a paragraph, the name stands alone, then an empty line, then the text. Only the first two lines, at most 2,000 characters, are looked at. Parsing them fails → beside the name. | `messaging-platforms.ts:129-156` |

### Platforms

| Id | Rule | TS file:line |
|---|---|---|
| F13 | Slack: limit 12,000; sent as `markdown_text` unrendered. Measured with each bare `@name` as long as `<@` + at least 12 characters + `>`. | V`slack/slack-messaging.ts:165-186` |
| F14 | Telegram: limit 4,096; two texts count: MarkdownV2 and the plain fallback. MarkdownV2 is sent with `parse_mode`; if Telegram answers 400 with `can't parse entities` (also `can't parse caption entities`), the same part is sent once more as plain text. | V`telegram/telegram-messaging.ts:267-301`; library `@chat-adapter/telegram`, `TELEGRAM_MARKDOWN_PARSE_ERROR_PATTERN` |
| F15 | Telegram's plain fallback: text without signs; a link or image as `label (address)`, only the label if it equals the address with or without `https://`, `http://`, `mailto:` and a closing `/`, only the address if there is no label. If nothing is left, the Markdown itself. | V`telegram/telegram-messaging.ts:169-193` |
| F16 | Telegram MarkdownV2: bold `*`, italic `_`, strikethrough `~`, code and fences, links, quotes with `>`; headings bold; list signs as text. Outside of entities the characters ``_ * [ ] ( ) ~ ` > # + - = \| { } . !`` and `\` are escaped; inside code only `` ` `` and `\`; inside a link's address only `)` and `\`. | Telegram Bot API, "MarkdownV2 style" |
| F17 | WhatsApp: limit 4,096 of the rendered text: bold `*`, italic `_`, strikethrough `~`, code as it is, headings bold, links as `label (address)`. | V`whatsapp/whatsapp-messaging.ts:174-204` |
| F18 | Lark: limit 28,000, counted in UTF-8 bytes of the JSON post content that `lark_post_content` builds. | V`lark/lark-messaging.ts:16-26, 52-56` |

## Access

None: text in, text out. Nothing is logged but the length and the kind of failure, never the reply.

## Transactions and order

None. The parts of one reply keep their order; MSG-4 sends them one after the other.

## Build steps

1. `tree.rs`: own small tree (`Node` with kind, children, value, source range) built from the chosen parser, and a writer for the kinds a piece can have. Keep the parser behind this one file.
2. `split.rs`: F1 to F10 on that tree. Follow M line by line; it is 340 lines and its order of decisions matters. Cheap length checks first (M:174-186), because `fits` is called often.
3. Renderers, each a plain function `&Node -> String`, without any network type.
4. `mod.rs`: `attributed_reply` (F12) and the table of limits; `split_outbound_body` calls it. Depth limit for parsing and for every walk over the tree: 100 levels, then F10.
5. Remove the old cutting only where this replaces it; `split_linq_reply` stays.

## Acceptance tests

`crates/adapters/tests/messaging_format.rs`:
1. Short, blank and exactly fitting bodies. (F2)
2. For 300 generated documents (fixed seed) and every platform: each part fits, no part is blank, and the visible words of all parts together equal those of the document. (F1, F4, F9)
3. Fence of 10,000 characters with a language; list of 200 items starting at 7; nested quote; a bold paragraph of 9,000 characters. (F5, F6)
4. Flags, family emoji and combined letters at the cut; surrogate pairs. (F7)
5. Reference links used in a later part; footnotes; a link of 5,000 characters. (F3, F8)
6. 1,000 nested quotes: no overflow, text arrives. (F10)
7. Names: paragraph, list, table, fence, heading at the start. (F12)
8. Telegram: every escaped character in text, in code, in an address; fallback for labels equal to the address; a 400 for parsing leads to one plain send, any other 400 does not. (F14–F16)
9. WhatsApp and Lark limits with two-byte and four-byte characters. (F17, F18)
10. Compare with TypeScript: 20 bodies and their parts, recorded by the coordinator from `splitMarkdown` before the run (its library must be installed for that) and handed over as a fixture file.

## Traps

- The limit is UTF-16 units, Rust strings are UTF-8. Convert at one place.
- A rendering can be longer than its Markdown (escapes): measuring the source alone is wrong.
- Do not trim the parts again in the sender.

## Open points

- **Owner decision:** a CommonMark and GFM parser that gives source positions, and a crate for characters as people see them (`unicode-segmentation`). A parser with a tree, positions and a writer saves most of `tree.rs`; `comrak` is the candidate, to be checked under the rule for new dependencies. Nothing else in the plan waits for this package: without it replies arrive, with Markdown signs on Telegram and WhatsApp and cuts inside links.
- The libraries TypeScript renders with are not in the repository. Small differences in MarkdownV2 and WhatsApp signs are acceptable if Telegram accepts the text; check with a test bot.
