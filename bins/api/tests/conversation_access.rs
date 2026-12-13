use rakazo_api::store::{InMemoryStore, StoreError};
use rakazo_contracts::ids::{Actor, Id};
use serde_json::json;

fn actor(user_id: &str, space_id: &str) -> Actor {
    Actor {
        user_id: Id::new(user_id).unwrap(),
        space_id: Id::new(space_id).unwrap(),
        email: format!("{user_id}@example.test"),
        is_deployment_owner: false,
    }
}

#[test]
fn memory_private_bots_resolve_each_members_chat() {
    let store = InMemoryStore::new();
    let alice = actor("alice", "team");
    let bob = actor("bob", "team");
    let former = actor("former", "team");
    store.seed_space("team", "Team", &["alice", "bob"], false);
    let bot = store
        .create_bot(
            &alice,
            &serde_json::from_value(json!({"name": "Private", "conversationMode": "private"}))
                .unwrap(),
        )
        .unwrap();
    let send = serde_json::from_value(json!({"botId": bot.id, "text": "membernote"})).unwrap();
    let page = serde_json::from_value(json!({"botId": bot.id})).unwrap();
    store.send_message(&alice, &send).unwrap();
    let own = store.thread_messages(&alice, &page).unwrap();
    let other = store.thread_messages(&bob, &page).unwrap();
    assert_eq!(own.messages.len(), 1);
    assert!(other.messages.is_empty());
    assert_ne!(own.thread_id, other.thread_id);
    assert_eq!(store.search_thread_messages(&alice, "membernote").len(), 1);
    assert!(store.search_thread_messages(&bob, "membernote").is_empty());
    assert!(matches!(
        store.thread_messages(&former, &page),
        Err(StoreError::NotFound)
    ));
    assert!(matches!(
        store.send_message(&former, &send),
        Err(StoreError::NotFound)
    ));
}
