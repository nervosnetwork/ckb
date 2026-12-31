use super::*;

#[test]
fn test_deserialize() {
    let s = r#"
    new_block_notify_script = "dasd"
    script_timeout = 1
    "#;

    let ret = toml::from_str::<Config>(s);
    assert!(ret.is_err());

    let s = r#"
    new_block_notify_script = "dasd"
    script_timeout = 100
    "#;
    let ret = toml::from_str::<Config>(s);
    assert!(ret.is_ok());
}
