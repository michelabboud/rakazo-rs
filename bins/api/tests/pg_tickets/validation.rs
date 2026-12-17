use super::*;

const TITLE_LIMIT: usize = 200;
const DESCRIPTION_LIMIT: usize = 20_000;
const COMMENT_LIMIT: usize = 10_000;
const SEARCH_LIMIT: usize = 200;
const REFERENCE_LIMIT: usize = 120;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn ticket_create_distinguishes_omission_from_null_and_validates_text_lengths() {
    with_tickets(true, async |area| {
        let bot = area.bot(&area.primary, &area.owner, "shared", false).await;
        let defaulted = make_ticket(&area, &bot, "Defaulted", None).await;
        assert!(defaulted["description"].is_null());
        assert_eq!(defaulted["priority"], "normal");

        let max_title = "🦀".repeat(TITLE_LIMIT / 2);
        let max_description = format!(" {} ", "🦀".repeat((DESCRIPTION_LIMIT - 2) / 2));
        let created = owner_call(
            &area,
            "tickets/create",
            json!({"title": format!("  {max_title}  "), "description": max_description, "assigneeBotId": bot}),
        )
        .await;
        assert!(created["title"] == max_title, "title trims before measuring");
        assert!(created["description"] == max_description, "description preserves padding");
        let max_comment = "🦀".repeat(COMMENT_LIMIT / 2);
        let written = owner_call(
            &area,
            "tickets/comment",
            json!({"ticketId": created["id"], "body": format!(" {max_comment} ")}),
        )
        .await;
        assert!(written["body"] == max_comment, "comment trims before measuring");
        let matches = owner_call(
            &area,
            "tickets/list",
            json!({"q": format!(" {} ", "🦀".repeat(SEARCH_LIMIT / 2))}),
        )
        .await;
        assert_eq!(matches["tickets"].as_array().expect("ticket list").len(), 1);
        assert_eq!(matches["tickets"][0]["id"], created["id"]);

        let before = ticket_rows(&area.pool).await;
        let input = json!({"title": "Denied", "assigneeBotId": bot});
        for (field, value) in [
            ("boardId", Value::Null),
            ("description", Value::Null),
            ("priority", Value::Null),
            ("title", Value::Null),
            ("assigneeBotId", Value::Null),
            ("title", json!("  ")),
            ("title", json!(format!("{max_title}x"))),
            ("description", json!(format!("{max_description} "))),
        ] {
            let mut input = input.clone();
            input[field] = value;
            owner_reply(&area, "tickets/create", input)
                .await
                .error(400, "BAD_REQUEST", "Input validation failed");
        }
        for (procedure, input) in [
            ("tickets/create", json!({"assigneeBotId": bot})),
            ("tickets/create", json!({"title": "Missing assignee"})),
            ("tickets/update", json!({"id": created["id"], "title": format!("{max_title}x")})),
            ("tickets/update", json!({"id": created["id"], "description": format!("{max_description} ")})),
            ("tickets/comment", json!({"ticketId": created["id"], "body": format!("{max_comment}x")})),
            ("tickets/list", json!({"q": format!("{}x", "🦀".repeat(SEARCH_LIMIT / 2))})),
            ("tickets/get", json!({"ref": format!("{}x", "🦀".repeat(REFERENCE_LIMIT / 2))})),
        ] {
            owner_reply(&area, procedure, input)
                .await
                .error(400, "BAD_REQUEST", "Input validation failed");
        }
        assert!(ticket_rows(&area.pool).await == before, "invalid inputs changed board data");
    })
    .await;
}
