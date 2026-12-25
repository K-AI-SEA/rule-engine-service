//! Bytes captured from the .NET service: what it stored, answered and hashed.

use chrono::Utc;
use rule_engine::engine::compile;
use rule_engine::json::{self, Encoder};
use rule_engine::logic::rule_etag;
use rule_engine::model::Template;

const SENT: &str = r#"{"aggregationField":"code","templates":[{"name":"r1","dataToMatch":{"eventId":"e1","n":">1.5"},
    "matchFragment":{"t":"é<\">\u00a0😀","x":1.50,"e":1E5}}]}"#;

fn template(text: &str) -> Template {
    let index = json::parse(text).unwrap();
    Template::read(index.root(text), Utc::now().naive_utc()).unwrap()
}

fn evaluate(rules: &str, event: &str) -> String {
    let compiled = compile(&template(rules)).unwrap();
    let index = json::parse(event).unwrap();
    let mut out = String::new();
    compiled.evaluate(index.root(event), Utc::now().naive_utc()).unwrap().write(&mut out);
    out
}

#[test]
fn a_rule_is_written_and_hashed_as_dotnet_does() {
    let rule = &template(SENT).rules[0];
    let mut relaxed = String::new();
    rule.write(&mut relaxed, Encoder::Relaxed);
    assert_eq!(
        relaxed,
        r#"{"name":"r1","dataToMatch":{"eventId":"e1","n":">1.5"},"matchFragment":{"t":"é<\">\u00A0\uD83D\uDE00","x":1.50,"e":1E5},"createdAt":"0001-01-01T00:00:00"}"#
    );
    assert_eq!(rule_etag(rule), "DF16A9465C7E6443");
}

#[test]
fn evaluate_answers_with_the_strict_encoder() {
    assert_eq!(
        evaluate(SENT, r#"{"eventId":"e1"}"#),
        r#"{"t":"\u00E9\u003C\u0022\u003E\u00A0\uD83D\uDE00","x":1.50,"e":1E5}"#
    );
}

#[test]
fn arrays_merge_on_the_aggregation_field_and_tokens_move_to_the_end() {
    let rules = r#"{"aggregationField":"code","templates":[
        {"name":"a","dataToMatch":{},"matchFragment":{"id":"{eventId}","list":[{"code":"x","v":1}],"z":true}},
        {"name":"b","dataToMatch":{},"matchFragment":{"list":[{"code":"x","v":2,"w":3},{"code":"y"}]}}]}"#;
    assert_eq!(
        evaluate(rules, r#"{"eventId":"e1"}"#),
        r#"{"list":[{"code":"x","v":2,"w":3},{"code":"y"}],"z":true,"id":"e1"}"#
    );
}

#[test]
fn text_that_is_not_json_is_refused() {
    for bad in ["", "{", "{\"a\":1,}", "[1,]", "01", "1.", "\"\u{1}\"", "// c\n{}", "{} {}", "{a:1}", "\"\\x\""] {
        assert!(json::parse(bad).is_none(), "{bad:?}");
    }
    assert!(json::parse(&format!("{}{}", "[".repeat(64), "]".repeat(64))).is_some());
    assert!(json::parse(&format!("{}{}", "[".repeat(65), "]".repeat(65))).is_none());
}
