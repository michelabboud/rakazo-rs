//! Formatting and splitting replies for each messenger
//! (MSG-25): Markdown in, platform-shaped parts out.
//! The parser choice is comrak plus `unicode-segmentation`
//! for grapheme cuts (owner decision, MSG-25 open points).
//!
//! `tree` holds the mdast-shaped tree and `writer`/`safe`
//! the markdown writer (the writer moved out of `tree.rs`
//! at the line cap); `split` is the `markdown-split.ts`
//! port; `telegram`/`whatsapp`/`slack` render per platform.

pub mod handlers;
pub mod safe;
pub mod slack;
pub mod split;
pub mod telegram;
pub mod tree;
pub mod whatsapp;
pub mod writer;

pub use split::split_markdown;

use tree::{parse_markdown, utf16_len};

/// The platforms MSG-25 formats for, with their limits
/// (F13, F14, F17, F18).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatPlatform {
    Slack,
    Telegram,
    WhatsApp,
    Lark,
}

impl FormatPlatform {
    pub fn id(self) -> &'static str {
        match self {
            FormatPlatform::Slack => "slack",
            FormatPlatform::Telegram => "telegram",
            FormatPlatform::WhatsApp => "whatsapp",
            FormatPlatform::Lark => "lark",
        }
    }

    pub fn limit(self) -> usize {
        match self {
            FormatPlatform::Slack => crate::messaging_rest::SLACK_MARKDOWN_LIMIT,
            FormatPlatform::Telegram => crate::messaging_rest::TELEGRAM_TEXT_LIMIT,
            FormatPlatform::WhatsApp => crate::messaging_rest::WHATSAPP_TEXT_LIMIT,
            FormatPlatform::Lark => crate::messaging_rest::LARK_POST_BYTE_LIMIT,
        }
    }

    /// Every text this platform may send for one Markdown
    /// part (F1): its rendering and any fallback, measured
    /// from the serialized part exactly as TS measures it.
    pub fn sent_texts(self, markdown: &str) -> Vec<String> {
        match self {
            FormatPlatform::Slack => slack::slack_payloads(markdown),
            FormatPlatform::Telegram => telegram::telegram_payloads_markdown(markdown),
            FormatPlatform::WhatsApp => whatsapp::whatsapp_payloads_markdown(markdown),
            FormatPlatform::Lark => vec![crate::messaging_rest::lark_post_content(markdown)],
        }
    }

    /// How one sent text counts against the limit: Lark
    /// counts the JSON body's UTF-8 bytes (its latin1
    /// reading), everything else UTF-16 units.
    pub fn sent_measure(self, text: &str) -> usize {
        match self {
            FormatPlatform::Lark => text.len(),
            _ => utf16_len(text),
        }
    }
}

/// A reply under its sender's name (F12): below the name
/// when the text opens with a non-paragraph block, beside
/// it otherwise.
pub fn attributed_reply(platform: Option<FormatPlatform>, sender: &str, text: &str) -> String {
    let below = platform.is_some() && opens_with_block(text);
    if below {
        format!("{sender}:\n\n{text}")
    } else {
        format!("{sender}: {text}")
    }
}

fn opens_with_block(markdown: &str) -> bool {
    // The first two lines decide the first block (a table
    // needs its second), bounded at 2,000 UTF-16 units.
    let head: String = markdown
        .splitn(2, '\n')
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .take(2_000)
        .collect();
    let head = head.split('\n').take(2).collect::<Vec<_>>().join("\n");
    match parse_markdown(&head) {
        Ok(tree) => tree
            .children
            .first()
            .is_some_and(|first| first.type_name() != "paragraph"),
        Err(_) => {
            tracing::warn!(
                chars = markdown.chars().count(),
                "kept a group reply beside its sender's name: parsing its start failed"
            );
            false
        }
    }
}

/// Which platform's emoji forms placeholders resolve to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmojiPlatform {
    Slack,
    Gchat,
}

/// `convertEmojiPlaceholders` from the chat core: every
/// `{{emoji:name}}` becomes the platform's form (the name
/// itself when the resolver does not know it).
pub fn convert_emoji_placeholders(text: &str, platform: EmojiPlatform) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(at) = find_ascii_case_insensitive(rest, "{{emoji:") else {
            out.push_str(rest);
            break;
        };
        let after = &rest[at + "{{emoji:".len()..];
        let name_len = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .map(char::len_utf8)
            .sum::<usize>();
        let name = &after[..name_len];
        if name.is_empty() || !after[name_len..].starts_with("}}") {
            out.push_str(&rest[..at + 2]);
            rest = &rest[at + 2..];
            continue;
        }
        out.push_str(&rest[..at]);
        match platform {
            EmojiPlatform::Slack => {
                out.push(':');
                out.push_str(emoji_slack(name));
                out.push(':');
            }
            EmojiPlatform::Gchat => out.push_str(emoji_gchat(name)),
        }
        rest = &after[name_len + 2..];
    }
    out
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let needle_lower = needle.to_ascii_lowercase();
    haystack
        .as_bytes()
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle_lower.as_bytes()))
}

fn emoji_entry(name: &str) -> Option<(&'static str, &'static str)> {
    EMOJI_MAP
        .iter()
        .find(|(entry_name, _, _)| *entry_name == name)
        .map(|(_, slack, gchat)| (*slack, *gchat))
}

fn emoji_slack(name: &str) -> &str {
    emoji_entry(name).map_or(name, |(slack, _)| slack)
}

fn emoji_gchat(name: &str) -> &str {
    emoji_entry(name).map_or(name, |(_, gchat)| gchat)
}

/// `DEFAULT_EMOJI_MAP` (chat core), first form per
/// platform; generated from the pinned package.
static EMOJI_MAP: &[(&str, &str, &str)] = &[
    ("100", "100", "💯"),
    ("angry", "angry", "😠"),
    ("arrow_down", "arrow_down", "⬇️"),
    ("arrow_left", "arrow_left", "⬅️"),
    ("arrow_right", "arrow_right", "➡️"),
    ("arrow_up", "arrow_up", "⬆️"),
    ("balloon", "balloon", "🎈"),
    ("beer", "beer", "🍺"),
    ("bell", "bell", "🔔"),
    ("black_circle", "black_circle", "⚫"),
    ("blue_circle", "large_blue_circle", "🔵"),
    ("boom", "boom", "💥"),
    ("bug", "bug", "🐛"),
    ("calendar", "calendar", "📅"),
    ("chart_down", "chart_with_downwards_trend", "📉"),
    ("chart_up", "chart_with_upwards_trend", "📈"),
    ("check", "white_check_mark", "✅"),
    ("clap", "clap", "👏"),
    ("clipboard", "clipboard", "📋"),
    ("clock", "clock1", "🕐"),
    ("cloud", "cloud", "☁️"),
    ("coffee", "coffee", "☕"),
    ("confetti", "confetti_ball", "🎊"),
    ("confused", "confused", "😕"),
    ("cool", "sunglasses", "😎"),
    ("cry", "sob", "😭"),
    ("email", "email", "📧"),
    ("exclamation", "exclamation", "❗"),
    ("eyes", "eyes", "👀"),
    ("facepalm", "facepalm", "🤦"),
    ("file", "page_facing_up", "📄"),
    ("fire", "fire", "🔥"),
    ("folder", "file_folder", "📁"),
    ("gear", "gear", "⚙️"),
    ("gift", "gift", "🎁"),
    ("green_circle", "large_green_circle", "🟢"),
    ("grimace", "grimacing", "😬"),
    ("hammer", "hammer", "🔨"),
    ("heart", "heart", "❤️"),
    ("hourglass", "hourglass", "⏳"),
    ("hug", "hugging_face", "🤗"),
    ("inbox", "inbox_tray", "📥"),
    ("info", "information_source", "ℹ️"),
    ("key", "key", "🔑"),
    ("laugh", "laughing", "😂"),
    ("lightbulb", "bulb", "💡"),
    ("lightning", "zap", "⚡"),
    ("link", "link", "🔗"),
    ("lock", "lock", "🔒"),
    ("love_eyes", "heart_eyes", "😍"),
    ("medal", "first_place_medal", "🥇"),
    ("megaphone", "mega", "📢"),
    ("memo", "memo", "📝"),
    ("mind_blown", "exploding_head", "🤯"),
    ("muscle", "muscle", "💪"),
    ("neutral", "neutral_face", "😐"),
    ("ok_hand", "ok_hand", "👌"),
    ("outbox", "outbox_tray", "📤"),
    ("package", "package", "📦"),
    ("party", "tada", "🎉"),
    ("pin", "pushpin", "📌"),
    ("pizza", "pizza", "🍕"),
    ("point_down", "point_down", "👇"),
    ("point_left", "point_left", "👈"),
    ("point_right", "point_right", "👉"),
    ("point_up", "point_up", "👆"),
    ("pray", "pray", "🙏"),
    ("question", "question", "❓"),
    ("rain", "rain_cloud", "🌧️"),
    ("rainbow", "rainbow", "🌈"),
    ("raised_hands", "raised_hands", "🙌"),
    ("red_circle", "red_circle", "🔴"),
    ("refresh", "arrows_counterclockwise", "🔄"),
    ("relieved", "relieved", "😌"),
    ("rocket", "rocket", "🚀"),
    ("rolling_eyes", "rolling_eyes", "🙄"),
    ("sad", "cry", "😢"),
    ("shrug", "shrug", "🤷"),
    ("sick", "nauseated_face", "🤢"),
    ("sleeping", "sleeping", "😴"),
    ("smile", "smile", "😊"),
    ("snow", "snowflake", "❄️"),
    ("sparkles", "sparkles", "✨"),
    ("speech_bubble", "speech_balloon", "💬"),
    ("star", "star", "⭐"),
    ("stop", "octagonal_sign", "🛑"),
    ("sun", "sunny", "☀️"),
    ("surprised", "open_mouth", "😮"),
    ("thinking", "thinking_face", "🤔"),
    ("thumbs_down", "-1", "👎"),
    ("thumbs_up", "+1", "👍"),
    ("trophy", "trophy", "🏆"),
    ("unlock", "unlock", "🔓"),
    ("warning", "warning", "⚠️"),
    ("wave", "wave", "👋"),
    ("white_circle", "white_circle", "⚪"),
    ("wink", "wink", "😉"),
    ("worried", "worried", "😟"),
    ("wrench", "wrench", "🔧"),
    ("x", "x", "❌"),
    ("yellow_circle", "large_yellow_circle", "🟡"),
    ("zany", "zany_face", "🤪"),
];
