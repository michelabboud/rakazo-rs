//! The `ask_user` tool (TOOL-11): one multiple-choice
//! question for the person, then the turn pauses until
//! they answer. Read-only: no approval gate, no effect
//! row. Validations and messages are TS
//! `pi-runtime-tools.ts` verbatim.

use std::sync::Arc;

use serde_json::{Value, json};

use super::context::ToolDeps;
use super::registry::{ToolRegistrar, ToolSpec};
use super::reply::{Finish, PreparedCall, ToolError, ToolReply};

const DESCRIPTION: &str = "Ask the user one short multiple-choice question with tappable options, then wait for their selection. Use this instead of listing two to four choices in text; they can still type their own. Put the content the user is deciding about, such as a draft email, in `detail`.";

/// TS `MAX_APPROVAL_DETAIL_LENGTH`.
const MAX_DETAIL_LEN: usize = 4000;

fn redact_detail(detail: &str, secrets: &[String]) -> String {
    let redacted = rakazo_core::secret_values::redact_secrets(detail, secrets);
    if redacted.chars().count() <= MAX_DETAIL_LEN {
        return redacted;
    }
    let capped: String = redacted.chars().take(MAX_DETAIL_LEN - 1).collect();
    format!("{capped}…")
}

fn string_arg(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Number(number)) => Some(number.to_string()),
        Some(Value::Bool(flag)) => Some(flag.to_string()),
        _ => None,
    }
}

/// TS prepare step: coerce the question default, redact
/// and cap `detail` so recorded arguments never hold the
/// raw value, and coerce options to strings.
fn prepare(
    ctx: Arc<super::context::RunToolContext>,
    mut call: PreparedCall,
) -> rakazo_adapters::types::BoxFuture<'static, Result<PreparedCall, ToolError>> {
    Box::pin(async move {
    if let Some(args) = call.args.as_object_mut() {
    let question = string_arg(args.get("question")).unwrap_or_else(|| "What should I use?".to_owned());
    args.insert("question".to_owned(), Value::String(question));
    if let Some(Value::String(detail)) = args.get("detail").cloned() {
        if detail.is_empty() {
            args.remove("detail");
        } else {
            let capped = redact_detail(&detail, &ctx.secret_values());
            args.insert("detail".to_owned(), Value::String(capped));
        }
    }
    if let Some(Value::Array(options)) = args.get("options").cloned() {
        let coerced: Vec<Value> = options
            .iter()
            .map(|option| match option {
                Value::String(text) => Value::String(text.clone()),
                Value::Number(number) => Value::String(number.to_string()),
                Value::Bool(flag) => Value::String(flag.to_string()),
                other => Value::String(other.to_string()),
            })
            .collect();
        args.insert("options".to_owned(), Value::Array(coerced));
    }
    }
    Ok(call)
    })
}

/// Register `ask_user`.
pub fn register(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
    registrar.tool({
        let mut spec = ToolSpec::read_only(
            "ask_user",
            DESCRIPTION,
            Arc::new(|_ctx, call| {
                Box::pin(async move {
                    let args = &call.args;
                    let options: Vec<String> = args
                        .get("options")
                        .and_then(Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .map(|item| {
                                    item.as_str().unwrap_or_default().trim().to_owned()
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let unique_count = options
                        .iter()
                        .collect::<std::collections::HashSet<_>>()
                        .len();
                    if !(2..=4).contains(&options.len())
                        || options
                            .iter()
                            .any(|option| option.is_empty() || option.chars().count() > 80)
                        || unique_count != options.len()
                    {
                        return Err(ToolError::Failed(
                            "ask_user requires two to four unique, non-empty options".to_owned(),
                        ));
                    }
                    let question = args
                        .get("question")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if question.trim().is_empty() {
                        return Err(ToolError::Failed(
                            "ask_user requires a question for the person. To finish without a message where staying silent is allowed, reply exactly NO_RESPONSE instead.".to_owned(),
                        ));
                    }
                    // Schema filler such as "placeholder" with "x"/"y" pauses
                    // the run on a card that asks nothing.
                    if !question.trim().contains(char::is_whitespace)
                        && options.iter().all(|option| option.chars().count() == 1)
                    {
                        return Err(ToolError::Failed(
                            "ask_user needs the actual question and choices for the person. If you do not need to ask, continue without it.".to_owned(),
                        ));
                    }
                    let actions: Vec<(String, String)> = options
                        .into_iter()
                        .enumerate()
                        .map(|(index, label)| (format!("choice-{}", index + 1), label))
                        .collect();
                    let detail = args
                        .get("detail")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty());
                    let value = rakazo_adapters::tools_executor::ask_paused_result(
                        &call.execution_id,
                        question,
                        detail,
                        &actions,
                    );
                    let mut reply = ToolReply::new(value);
                    reply.finish = Finish::Pause;
                    Ok(reply)
                })
            }),
        );
        spec.input_schema = json!({
            "type": "object",
            "properties": {
                "question": {"type": "string", "maxLength": 240},
                "detail": {"type": "string", "maxLength": 4000},
                "options": {
                    "type": "array",
                    "items": {"type": "string", "minLength": 1, "maxLength": 80},
                    "minItems": 2,
                    "maxItems": 4,
                    "uniqueItems": true,
                },
            },
            "required": ["question", "options"],
        });
        spec.prepare = Some(Arc::new(prepare));
        spec
    });
}
