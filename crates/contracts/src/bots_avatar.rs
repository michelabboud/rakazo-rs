//! TS source: ~/projects/rakazo/packages/contracts/src/bots/bot-avatar.ts
//! Ported Zod schemas as serde structs; JSON field names identical to TS.

use serde::{Deserialize, Serialize};
use validator::ValidationError;

/// TS `BotAvatarSetSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotAvatarSet {
    Organic,
    Rakazo,
}

pub const DEFAULT_NEW_BOT_AVATAR_SET: BotAvatarSet = BotAvatarSet::Organic;

/// TS `resolveBotAvatarSet`.
pub fn resolve_bot_avatar_set(value: Option<&str>) -> BotAvatarSet {
    if value == Some("rakazo") {
        BotAvatarSet::Rakazo
    } else {
        BotAvatarSet::Organic
    }
}

/// TS `BotColorDef`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotColorDef {
    pub id: &'static str,
    pub name: &'static str,
    /// The bot's one color: its avatar, name and bubble all start from it.
    pub hex: &'static str,
    /// Deeper value this color was stored as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_hex: Option<&'static str>,
}

/// The one bot palette: every picker offers it and the server assigns from it.
pub const BOT_COLOR_LIST: [BotColorDef; 11] = [
    BotColorDef {
        id: "white",
        name: "Staff White",
        hex: "#FFFFFF",
        previous_hex: None,
    },
    BotColorDef {
        id: "violet",
        name: "Executive Violet",
        hex: "#A97EFE",
        previous_hex: Some("#8B5CF6"),
    },
    BotColorDef {
        id: "green",
        name: "Emerald",
        hex: "#00C972",
        previous_hex: Some("#10B981"),
    },
    BotColorDef {
        id: "orange",
        name: "Forge Orange",
        hex: "#FF781C",
        previous_hex: Some("#F97316"),
    },
    BotColorDef {
        id: "cyan",
        name: "Cyber Cyan",
        hex: "#1CC3B0",
        previous_hex: Some("#06B6D4"),
    },
    BotColorDef {
        id: "blue",
        name: "Cobalt Blue",
        hex: "#2A92FE",
        previous_hex: Some("#3B82F6"),
    },
    BotColorDef {
        id: "yellow",
        name: "Amber Gold",
        hex: "#FFAF38",
        previous_hex: Some("#EAB308"),
    },
    BotColorDef {
        id: "brown",
        name: "Caramel Bronze",
        hex: "#A27952",
        previous_hex: Some("#8D6E63"),
    },
    BotColorDef {
        id: "red",
        name: "Crimson Red",
        hex: "#FF3E51",
        previous_hex: Some("#EF4444"),
    },
    BotColorDef {
        id: "magenta",
        name: "Neon Pink",
        hex: "#FF5EB1",
        previous_hex: Some("#EC4899"),
    },
    BotColorDef {
        id: "gray",
        name: "Slate Silver",
        hex: "#94A3B8",
        previous_hex: Some("#64748B"),
    },
];

/// TS `BOT_COLORS` (hex values of `BOT_COLOR_LIST`, in order).
pub const BOT_COLORS: [&str; 11] = [
    "#FFFFFF", "#A97EFE", "#00C972", "#FF781C", "#1CC3B0", "#2A92FE", "#FFAF38", "#A27952",
    "#FF3E51", "#FF5EB1", "#94A3B8",
];

/// Matches the eight shipped mascot shapes.
pub const BOT_AVATAR_SHAPE_COUNT: usize = 8;
/// Cap on persisted avatar values (TS `BOT_AVATAR_VALUE_MAX_LENGTH`).
pub const BOT_AVATAR_VALUE_MAX_LENGTH: usize = 200_000;
pub const BOT_AVATAR_FILE_PATH: &str = "/api/v1/bot-avatars";

fn is_hex_color(s: &str) -> bool {
    let Some(hex) = s.strip_prefix('#') else {
        return false;
    };
    (hex.len() == 3 || hex.len() == 6) && hex.chars().all(|c| c.is_ascii_hexdigit())
}

fn is_shape_value(s: &str) -> bool {
    let Some((color, shape)) = s.split_once("::shape_") else {
        return false;
    };
    is_hex_color(color) && !shape.is_empty() && shape.chars().all(|c| c.is_ascii_digit())
}

fn is_data_image(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("data:image/") else {
        return false;
    };
    let Some((kind, b64)) = rest.split_once(";base64,") else {
        return false;
    };
    if !matches!(kind, "png" | "jpeg" | "webp" | "gif") || b64.is_empty() {
        return false;
    }
    let padding = b64.chars().rev().take_while(|c| *c == '=').count();
    padding <= 2
        && b64[..b64.len() - padding]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/')
}

/// TS `isBotAvatarFileUrl` without regex: `/api/v1/bot-avatars/<word>/<word>/<32 hex>`.
pub fn is_bot_avatar_file_url(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("/api/v1/bot-avatars/") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('/').collect();
    parts.len() == 3
        && parts[..2]
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        && parts[2].len() == 32
        && parts[2]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

/// TS `botAvatarFileUrl`.
pub fn bot_avatar_file_url(space_id: &str, bot_id: &str, version: &str) -> Option<String> {
    let url = format!("{BOT_AVATAR_FILE_PATH}/{space_id}/{bot_id}/{version}");
    if is_bot_avatar_file_url(&url) {
        Some(url)
    } else {
        None
    }
}

/// TS `ParsedBotAvatar` discriminated union on `kind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ParsedBotAvatar {
    Image { image_url: String },
    Shape { color: String, shape_index: usize },
    Color { color: String },
    Other { raw: String },
}

/// TS `parseBotAvatarValue`.
pub fn parse_bot_avatar_value(raw: &str) -> ParsedBotAvatar {
    if raw.starts_with("data:image/") || is_bot_avatar_file_url(raw) {
        return ParsedBotAvatar::Image {
            image_url: raw.to_string(),
        };
    }
    if let Some((color, shape)) = raw.split_once("::shape_") {
        let color = if color.is_empty() { "#F97316" } else { color };
        let parsed: usize = if !shape.is_empty() && shape.chars().all(|c| c.is_ascii_digit()) {
            shape.parse().unwrap_or(0)
        } else {
            0
        };
        return ParsedBotAvatar::Shape {
            color: color.to_string(),
            shape_index: parsed % BOT_AVATAR_SHAPE_COUNT,
        };
    }
    if is_hex_color(raw) {
        return ParsedBotAvatar::Color {
            color: raw.to_string(),
        };
    }
    ParsedBotAvatar::Other {
        raw: raw.to_string(),
    }
}

/// TS `isBotAvatarValue`.
pub fn is_bot_avatar_value(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= BOT_AVATAR_VALUE_MAX_LENGTH
        && (is_hex_color(raw) || is_shape_value(raw) || is_data_image(raw))
}

/// `validator` custom fn for TS `BotAvatarValueSchema` refine ("Invalid bot avatar").
pub fn validate_bot_avatar_value(value: &str) -> Result<(), ValidationError> {
    if is_bot_avatar_value(value) {
        Ok(())
    } else {
        Err(ValidationError::new("invalid_bot_avatar"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_and_avatar_parsing() {
        assert_eq!(BOT_COLOR_LIST.len(), 11);
        assert_eq!(BOT_COLORS[1], "#A97EFE");
        assert!(is_bot_avatar_value("#A97EFE"));
        assert!(is_bot_avatar_value("#fff"));
        assert!(is_bot_avatar_value("#FF781C::shape_3"));
        assert!(!is_bot_avatar_value("not-a-color"));
        assert_eq!(
            parse_bot_avatar_value("#FF781C::shape_10"),
            ParsedBotAvatar::Shape {
                color: "#FF781C".to_string(),
                shape_index: 2
            }
        );
        assert!(matches!(
            parse_bot_avatar_value("#FFF"),
            ParsedBotAvatar::Color { .. }
        ));
    }
}
