//! Hiding used cards and tokens in later runs
//! (BIL-17 F6): every card and payment token this bot
//! used in the last seven days, in the forms a page
//! or model might echo back. A checkout can keep or
//! copy one after the run that typed it, so each run
//! hides them before anything reaches the model.

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::secrets::SecretError;

use super::rows::load_redaction_rows;
use super::{PurchaseRun, PurchaseService, Result};

/// How long a used card or token stays worth hiding.
pub const REDACTION_WINDOW_MS: i64 = 7 * 24 * 60 * 60_000;

/// The forms a card number is hidden in: as given,
/// digits only, grouped by four with spaces or
/// hyphens, and the 4-6-4/4-6-5 printings.
pub fn card_redaction_forms(number: &str) -> Vec<String> {
    let digits: String = number.chars().filter(|c| c.is_ascii_digit()).collect();
    let grouped = group_by_four(&digits, ' ');
    let hyphenated = group_by_four(&digits, '-');
    let mut forms: Vec<String> = vec![
        number.to_owned(),
        digits.clone(),
        grouped,
        hyphenated,
    ];
    let digit_chars: Vec<char> = digits.chars().collect();
    if digit_chars.len() == 14 || digit_chars.len() == 15 {
        let g1: String = digit_chars[..4].iter().collect();
        let g2: String = digit_chars[4..10].iter().collect();
        let g3: String = digit_chars[10..].iter().collect();
        forms.push(format!("{g1} {g2} {g3}"));
        forms.push(format!("{g1}-{g2}-{g3}"));
    }
    let mut seen = std::collections::HashSet::new();
    forms.retain(|form| !form.is_empty() && seen.insert(form.clone()));
    forms
}

fn group_by_four(digits: &str, sep: char) -> String {
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && i % 4 == 0 {
            out.push(sep);
        }
        out.push(c);
    }
    out
}

/// The secret-store record id for a purchase card.
pub fn purchase_card_record_id(purchase_id: &str) -> String {
    format!("purchase-card:{purchase_id}")
}

/// The secret-store record id for a purchase token.
pub fn purchase_token_record_id(purchase_id: &str) -> String {
    format!("purchase-token:{purchase_id}")
}

impl PurchaseService {
    /// Every card and token form this bot used in the
    /// last 7 days (F6). A value that cannot be opened
    /// is skipped with a warning, never failing the run.
    pub async fn load_purchase_redactions(&self, run: &PurchaseRun) -> Result<Vec<String>> {
        let since = Utc::now() - chrono::Duration::milliseconds(REDACTION_WINDOW_MS);
        let rows = load_redaction_rows(
            &self.pool,
            &run.space_id,
            &run.user_id,
            &run.bot_id,
            since,
        )
        .await?;
        let mut forms: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (id, card_ciphertext, token_ciphertext) in rows {
            let loaded = self.load_row_forms(&id, &card_ciphertext, &token_ciphertext).await;
            match loaded {
                Ok(row_forms) => {
                    for form in row_forms {
                        if seen.insert(form.clone()) {
                            forms.push(form);
                        }
                    }
                }
                Err(_) => {
                    // Kind only: the value itself is
                    // the thing being hidden.
                    tracing::warn!("purchase redaction could not be loaded");
                }
            }
        }
        Ok(forms)
    }

    async fn load_row_forms(
        &self,
        purchase_id: &str,
        card_ciphertext: &Option<String>,
        token_ciphertext: &Option<String>,
    ) -> std::result::Result<Vec<String>, SecretError> {
        let mut forms = Vec::new();
        if let Some(ciphertext) = card_ciphertext {
            let number = self
                .secrets
                .load(ciphertext, &purchase_card_record_id(purchase_id))
                .await?;
            forms.extend(card_redaction_forms(number.as_str()));
        }
        if let Some(ciphertext) = token_ciphertext {
            let text = self
                .secrets
                .load(ciphertext, &purchase_token_record_id(purchase_id))
                .await?;
            if let Ok(Value::Array(tokens)) =
                serde_json::from_str::<Value>(text.as_str())
            {
                for token in tokens.iter().filter_map(Value::as_str) {
                    if !token.is_empty() {
                        forms.push(token.to_owned());
                    }
                }
            }
        }
        Ok(forms)
    }
}

/// The redaction window start for a given moment.
pub fn redaction_since(now: DateTime<Utc>) -> DateTime<Utc> {
    now - chrono::Duration::milliseconds(REDACTION_WINDOW_MS)
}

