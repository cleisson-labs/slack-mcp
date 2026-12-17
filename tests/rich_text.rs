use serde_json::json;
use slack_mcp::drafts;

#[test]
fn next_client_last_updated_ts_advances_and_rejects_malformed() {
    assert_eq!(
        drafts::next_client_last_updated_ts("1795000000.138027").as_deref(),
        Some("1795000000.138028")
    );
    assert_eq!(
        drafts::next_client_last_updated_ts("1795000000.999999").as_deref(),
        Some("1795000001.000000")
    );
    assert_eq!(
        drafts::next_client_last_updated_ts("1795000000.5").as_deref(),
        Some("1795000000.500001")
    );
    assert_eq!(
        drafts::next_client_last_updated_ts("1795000000").as_deref(),
        Some("1795000000.000001")
    );
    for bad in [
        "",
        "   ",
        "1795000000.",
        "1795000000.1234567",
        "1.2.3",
        "abc",
        "-1.0",
    ] {
        assert_eq!(
            drafts::next_client_last_updated_ts(bad),
            None,
            "bad={bad:?}"
        );
    }
}

#[test]
fn rich_text_blocks_converts_slack_mrkdwn_inline_and_blocks() {
    let inline = drafts::text_to_rich_text_blocks(
        "Use `cargo test` for *bold*, _italic_, ~strike~, *_both_*, `*raw*`, ``a ` b``, `` ` ``, *run `a * b` now*!",
    );
    assert_eq!(
        inline[0]["elements"][0]["elements"],
        json!([
            { "type": "text", "text": "Use " },
            { "type": "text", "text": "cargo test", "style": { "code": true } },
            { "type": "text", "text": " for " },
            { "type": "text", "text": "bold", "style": { "bold": true } },
            { "type": "text", "text": ", " },
            { "type": "text", "text": "italic", "style": { "italic": true } },
            { "type": "text", "text": ", " },
            { "type": "text", "text": "strike", "style": { "strike": true } },
            { "type": "text", "text": ", " },
            { "type": "text", "text": "both", "style": { "bold": true, "italic": true } },
            { "type": "text", "text": ", " },
            { "type": "text", "text": "*raw*", "style": { "code": true } },
            { "type": "text", "text": ", " },
            { "type": "text", "text": "a ` b", "style": { "code": true } },
            { "type": "text", "text": ", " },
            { "type": "text", "text": "`", "style": { "code": true } },
            { "type": "text", "text": ", " },
            { "type": "text", "text": "run ", "style": { "bold": true } },
            { "type": "text", "text": "a * b", "style": { "bold": true, "code": true } },
            { "type": "text", "text": " now", "style": { "bold": true } },
            { "type": "text", "text": "!" }
        ])
    );

    let literal =
        "snake_case_name 2*3*4 a~b~c * not bold * **gfm** Vec<String> `` `open 12:30:00 std::fmt";
    let lit_blocks = drafts::text_to_rich_text_blocks(literal);
    assert_eq!(
        lit_blocks[0]["elements"][0]["elements"],
        json!([{ "type": "text", "text": literal }])
    );

    let tokens = drafts::text_to_rich_text_blocks(
        "Hi <@U01234567|alice> in <#C01234567|eng> <!subteam^S01234567|@team> <!here> <https://example.com|docs> https://example.com/a_b_(c). (https://example.com/p) <javascript:alert(1)> :white_check_mark: :-1:",
    );
    assert_eq!(
        tokens[0]["elements"][0]["elements"],
        json!([
            { "type": "text", "text": "Hi " },
            { "type": "user", "user_id": "U01234567" },
            { "type": "text", "text": " in " },
            { "type": "channel", "channel_id": "C01234567" },
            { "type": "text", "text": " " },
            { "type": "usergroup", "usergroup_id": "S01234567" },
            { "type": "text", "text": " " },
            { "type": "broadcast", "range": "here" },
            { "type": "text", "text": " " },
            { "type": "link", "url": "https://example.com", "text": "docs" },
            { "type": "text", "text": " " },
            { "type": "link", "url": "https://example.com/a_b_(c)" },
            { "type": "text", "text": ". (" },
            { "type": "link", "url": "https://example.com/p" },
            { "type": "text", "text": ") <javascript:alert(1)> " },
            { "type": "emoji", "name": "white_check_mark" },
            { "type": "text", "text": " " },
            { "type": "emoji", "name": "-1" }
        ])
    );

    let structured = drafts::text_to_rich_text_blocks(
        "Para 1\n\nPara 2\n> line 1\n> *line 2*\n- one\n* two\n• three\n  - nested\n3. third\n4. fourth\nOutro",
    );
    assert_eq!(
        structured[0]["elements"],
        json!([
            {
                "type": "rich_text_section",
                "elements": [{ "type": "text", "text": "Para 1\n\nPara 2" }]
            },
            {
                "type": "rich_text_quote",
                "elements": [
                    { "type": "text", "text": "line 1\n" },
                    { "type": "text", "text": "line 2", "style": { "bold": true } }
                ]
            },
            {
                "type": "rich_text_list",
                "style": "bullet",
                "indent": 0,
                "elements": [
                    { "type": "rich_text_section", "elements": [{ "type": "text", "text": "one" }] },
                    { "type": "rich_text_section", "elements": [{ "type": "text", "text": "two" }] },
                    { "type": "rich_text_section", "elements": [{ "type": "text", "text": "three" }] }
                ]
            },
            {
                "type": "rich_text_list",
                "style": "bullet",
                "indent": 1,
                "elements": [
                    { "type": "rich_text_section", "elements": [{ "type": "text", "text": "nested" }] }
                ]
            },
            {
                "type": "rich_text_list",
                "style": "ordered",
                "indent": 0,
                "offset": 2,
                "elements": [
                    { "type": "rich_text_section", "elements": [{ "type": "text", "text": "third" }] },
                    { "type": "rich_text_section", "elements": [{ "type": "text", "text": "fourth" }] }
                ]
            },
            {
                "type": "rich_text_section",
                "elements": [{ "type": "text", "text": "Outro" }]
            }
        ])
    );

    // Bold wrapping a bare URL containing '*' stays intact until the outer closing '*'.
    let bold_url = drafts::text_to_rich_text_blocks(
        "*see https://example.com/a*b* and *https://example.com/x*",
    );
    assert_eq!(
        bold_url[0]["elements"][0]["elements"],
        json!([
            { "type": "text", "text": "see ", "style": { "bold": true } },
            { "type": "link", "url": "https://example.com/a*b", "style": { "bold": true } },
            { "type": "text", "text": " and " },
            { "type": "link", "url": "https://example.com/x", "style": { "bold": true } }
        ])
    );
}
