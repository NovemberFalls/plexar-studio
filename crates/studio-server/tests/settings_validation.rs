//! settings.json store: validation, deep merge, unknown-key preservation.

use serde_json::json;
use studio_server::settings::{validate, SettingsStore};

#[test]
fn defaults_when_no_file() {
    let d = tempfile::tempdir().unwrap();
    let s = SettingsStore::new(d.path()).read();
    assert_eq!(s["data"]["retention_days"], 90);
    assert_eq!(s["remote"]["enabled"], false);
}

#[test]
fn corrupt_file_reads_as_defaults() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("settings.json"), "{not json").unwrap();
    assert_eq!(SettingsStore::new(d.path()).read()["terminal"]["font_size"], 13);
    std::fs::write(d.path().join("settings.json"), "[1,2]").unwrap();
    assert_eq!(SettingsStore::new(d.path()).read()["terminal"]["font_size"], 13);
}

#[test]
fn unknown_keys_on_disk_survive_read_and_save() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("settings.json"),
        r#"{"future_section":{"x":1},"terminal":{"font_size":15,"future_leaf":"keep"},"providers":{"lane_broker":{"on":true}}}"#,
    )
    .unwrap();
    let st = SettingsStore::new(d.path());
    let r = st.read();
    assert_eq!(r["future_section"]["x"], 1);
    assert_eq!(r["terminal"]["font_size"], 15);
    st.update(&json!({"terminal": {"scrollback": 2000}})).unwrap();
    let disk: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(d.path().join("settings.json")).unwrap()).unwrap();
    assert_eq!(disk["future_section"]["x"], 1);
    assert_eq!(disk["terminal"]["future_leaf"], "keep");
    assert_eq!(disk["terminal"]["font_size"], 15);
    assert_eq!(disk["terminal"]["scrollback"], 2000);
    assert_eq!(disk["providers"]["lane_broker"]["on"], true);
}

#[test]
fn unknown_top_level_section_is_rejected() {
    let e = validate(&json!({"nope": {}})).unwrap_err();
    assert!(e.contains("unknown settings section 'nope'"), "{e}");
    assert!(validate(&json!({"terminal": {}})).is_ok());
}

#[test]
fn patch_must_be_object() {
    assert!(validate(&json!([1])).is_err());
}

#[test]
fn bool_is_not_a_number_and_number_is_not_a_bool() {
    assert!(validate(&json!({"terminal": {"font_size": true}})).is_err());
    assert!(validate(&json!({"terminal": {"cursor_blink": 1}})).is_err());
    assert!(validate(&json!({"terminal": {"cursor_blink": false}})).is_ok());
}

#[test]
fn int_and_float_interchange_for_numeric_defaults() {
    assert!(validate(&json!({"providers": {"vllm": {"gpu_util": 1}}})).is_ok());
    assert!(validate(&json!({"terminal": {"font_size": 14.0}})).is_ok());
}

#[test]
fn bounds() {
    let cases = [
        ("terminal", "font_size", 7, 8),
        ("terminal", "scrollback", 99, 100),
        ("data", "retention_days", 0, 1),
        ("sessions", "max_sessions", 1025, 0),
        ("appearance", "glow_size", 49, 48),
    ];
    for (sec, key, bad, good) in cases {
        assert!(validate(&json!({sec: {key: bad}})).is_err(), "{sec}.{key}={bad}");
        assert!(validate(&json!({sec: {key: good}})).is_ok(), "{sec}.{key}={good}");
    }
    assert!(validate(&json!({"spend": {"monthly_reset_day": 29}})).is_err());
    assert!(validate(&json!({"spend": {"monthly_reset_day": 28}})).is_ok());
    assert!(validate(&json!({"providers": {"vllm": {"gpu_util": 0.04}}})).is_err());
    assert!(validate(&json!({"appearance": {"background": {"dim": 0.96}}})).is_err());
    assert!(validate(&json!({"appearance": {"background": {"dim": 0.95}}})).is_ok());
}

#[test]
fn int_leaves_reject_fractions() {
    assert!(validate(&json!({"appearance": {"background": {"blur": 3.5}}})).is_err());
    assert!(validate(&json!({"appearance": {"background": {"blur": 3.0}}})).is_ok());
    assert!(validate(&json!({"remote": {"lan": {"port": 9000.5}}})).is_err());
    assert!(validate(&json!({"remote": {"lan": {"port": 80}}})).is_err());
}

#[test]
fn enums() {
    assert!(validate(&json!({"spend": {"mode": "free"}})).is_err());
    assert!(validate(&json!({"spend": {"mode": "api"}})).is_ok());
    assert!(validate(&json!({"dictation": {"device": "tpu"}})).is_err());
    assert!(validate(&json!({"dictation": {"device": "gpu"}})).is_ok());
}

#[test]
fn caps_are_positive_or_null_never_zero() {
    assert!(validate(&json!({"spend": {"caps": {"real_usd": 0}}})).is_err());
    assert!(validate(&json!({"spend": {"caps": {"real_usd": -1}}})).is_err());
    assert!(validate(&json!({"spend": {"caps": {"real_usd": "5"}}})).is_err());
    assert!(validate(&json!({"spend": {"caps": {"real_usd": true}}})).is_err());
    assert!(validate(&json!({"spend": {"caps": {"real_usd": 5}}})).is_ok());
    assert!(validate(&json!({"spend": {"caps": {"real_usd": null}}})).is_ok());
}

#[test]
fn dictation_language_and_vocabulary() {
    assert!(validate(&json!({"dictation": {"language": "EN"}})).is_err());
    assert!(validate(&json!({"dictation": {"language": "engl"}})).is_err());
    assert!(validate(&json!({"dictation": {"language": ""}})).is_ok());
    assert!(validate(&json!({"dictation": {"language": "de"}})).is_ok());
    assert!(validate(&json!({"dictation": {"vocabulary": "x".repeat(501)}})).is_err());
    assert!(validate(&json!({"dictation": {"vocabulary": "x".repeat(500)}})).is_ok());
}

#[test]
fn freeform_leaves_replace_wholesale_so_deletion_works() {
    let d = tempfile::tempdir().unwrap();
    let st = SettingsStore::new(d.path());
    st.update(&json!({"system": {"keybindings": {"pane.next": "a", "pane.prev": "b"}}})).unwrap();
    let r = st.update(&json!({"system": {"keybindings": {"pane.next": "c"}}})).unwrap();
    assert_eq!(r["system"]["keybindings"], json!({"pane.next": "c"}));
    let r = st.update(&json!({"appearance": {"token_overrides": {}}})).unwrap();
    assert_eq!(r["appearance"]["token_overrides"], json!({}));
    assert!(validate(&json!({"system": {"keybindings": "x"}})).is_err());
}

#[test]
fn invalid_patch_writes_nothing() {
    let d = tempfile::tempdir().unwrap();
    let st = SettingsStore::new(d.path());
    st.update(&json!({"terminal": {"font_size": 14}})).unwrap();
    let before = std::fs::read_to_string(d.path().join("settings.json")).unwrap();
    assert!(st.update(&json!({"terminal": {"font_size": 15}, "data": {"retention_days": 0}})).is_err());
    assert_eq!(std::fs::read_to_string(d.path().join("settings.json")).unwrap(), before);
}

#[test]
fn null_is_allowed_for_known_leaves() {
    assert!(validate(&json!({"sessions": {"model": null}})).is_ok());
    assert!(validate(&json!({"terminal": {"font_size": null}})).is_ok());
}

#[test]
fn config_json_holds_secrets_separately() {
    let d = tempfile::tempdir().unwrap();
    let st = SettingsStore::new(d.path());
    st.update_config(|c| {
        c.insert("openrouter_api_key".into(), json!("sk-secret"));
    })
    .unwrap();
    assert_eq!(st.read_config()["openrouter_api_key"], "sk-secret");
    assert!(!st.read().to_string().contains("sk-secret"));
}

/// A machine with two cards saves "gpu:1"; a word that is not a card is still refused.
#[test]
fn dictation_device_takes_a_named_card() {
    assert!(studio_server::settings::validate(&serde_json::json!({"dictation": {"device": "gpu:1"}})).is_ok());
    assert!(studio_server::settings::validate(&serde_json::json!({"dictation": {"device": "gpu:"}})).is_err());
    assert!(studio_server::settings::validate(&serde_json::json!({"dictation": {"device": "gpu:x"}})).is_err());
    assert!(studio_server::settings::validate(&serde_json::json!({"dictation": {"device": "banana"}})).is_err());
}
