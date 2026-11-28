use super::*;

#[test]
fn adds_subscription_methods_when_missing() {
    let mut doc = json!({
        "methods": [],
        "tags": []
    });

    patch_document(&mut doc);

    let methods = doc["methods"].as_array().expect("methods should be array");
    let names: HashSet<&str> = methods
        .iter()
        .filter_map(|m| m.get("name").and_then(Value::as_str))
        .collect();

    assert!(names.contains("subscribe"));
    assert!(names.contains("unsubscribe"));

    let tags = doc["tags"].as_array().expect("tags should be array");
    let has_subscription_tag = tags
        .iter()
        .any(|tag| tag.get("name").and_then(Value::as_str) == Some("Subscription"));
    assert!(has_subscription_tag);
}

#[test]
fn does_not_duplicate_existing_subscription_methods() {
    let mut doc = json!({
        "methods": [subscribe_method(), unsubscribe_method()],
        "tags": []
    });

    patch_document(&mut doc);

    let methods = doc["methods"].as_array().expect("methods should be array");
    let subscribe_count = methods
        .iter()
        .filter(|m| m.get("name").and_then(Value::as_str) == Some("subscribe"))
        .count();
    let unsubscribe_count = methods
        .iter()
        .filter(|m| m.get("name").and_then(Value::as_str) == Some("unsubscribe"))
        .count();

    assert_eq!(subscribe_count, 1);
    assert_eq!(unsubscribe_count, 1);
}
