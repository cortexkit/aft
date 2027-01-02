use super::{test_launcher::Unconfined, write_format_validate, Config, A03_SYNTAX_PARSES};

#[test]
fn syntax_parse_count_follows_post_write_verdict() {
    let files = tempfile::tempdir().unwrap();
    let config = Config {
        format_on_edit: false,
        ..Config::default()
    };
    let clean = "fn answer() -> u32 { 42 }\n";
    let broken = "fn answer( {\n";
    let updated = "fn answer() -> u32 { 43 }\n";
    let still_broken = "fn answer( { return\n";
    for (extension, original, edited, valid, rolled_back, parses) in [
        ("rs", clean, updated, Some(true), false, 1),
        ("rs", broken, updated, Some(true), false, 1),
        ("rs", clean, broken, Some(false), true, 2),
        ("rs", broken, still_broken, Some(false), false, 2),
        ("txt", clean, broken, None, false, 0),
    ] {
        let path = files.path().join(format!("answer.{extension}"));
        std::fs::write(&path, original).unwrap();
        A03_SYNTAX_PARSES.set(0);
        let result =
            write_format_validate(&Unconfined, &path, edited, &config, &serde_json::json!({}))
                .unwrap();
        assert_eq!(result.syntax_valid, valid);
        assert_eq!(result.syntax_error_line, None);
        assert_eq!(result.syntax_skipped_reason, None);
        assert_eq!(result.rolled_back, rolled_back);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            if rolled_back { original } else { edited }
        );
        assert_eq!(A03_SYNTAX_PARSES.get(), parses);
    }
}
