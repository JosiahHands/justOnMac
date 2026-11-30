use just_on_mac::vdf::parse;

#[test]
fn reads_values_and_nested_blocks() {
    let file = parse("\"Root\"\n{\n\t\"Name\"\t\t\"Just Cause 3\"\n\t\"Empty\" { }\n}\n").unwrap();
    let root = file.block("root").unwrap();

    assert_eq!(root.text("name"), Some("Just Cause 3"));
    assert_eq!(root.blocks().count(), 1);
    assert!(root.block("name").is_none());
    assert!(root.text("empty").is_none());
    assert!(root.text("missing").is_none());
}

#[test]
fn reads_special_characters() {
    let file = parse(r#""path" "/Volumes/My \"Games\" {1}\\é""#).unwrap();
    assert_eq!(file.text("path"), Some(r#"/Volumes/My "Games" {1}\é"#));
}

#[test]
fn rejects_damaged_files() {
    for text in [
        "\"a\" {",
        "\"a\" { \"b\" }",
        "\"a\"",
        "\"a\" \"b",
        "\"a\" \"b\\",
        "}",
        "abc",
    ] {
        assert!(parse(text).is_err(), "{text:?}");
    }
}
