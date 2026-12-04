use super::*;

#[test]
fn parallel_results_come_from_its_structured_answer() {
    let body = r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"{}"}],"isError":false,
        "structuredContent":{"search_id":"s","results":[
          {"url":"https://student.cs.uwaterloo.ca/~isg/res/mips/opcodes","title":"\n  MIPS Encoding Reference\n ",
           "publish_date":null,"excerpts":["Each MIPS instruction is encoded\nin exactly one word.","Three formats."]},
          {"url":"https://two.example/","title":null,"excerpts":[]}]}}}"#;
    let results = parallel_results(&mcp_result(body).unwrap(), 8);
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["title"], "MIPS Encoding Reference");
    assert_eq!(
        results[0]["url"],
        "https://student.cs.uwaterloo.ca/~isg/res/mips/opcodes"
    );
    assert_eq!(
        results[0]["snippet"],
        "Each MIPS instruction is encoded in exactly one word. Three formats."
    );
    assert_eq!(results[1]["title"], "");
}

#[test]
fn exa_results_come_from_its_event_stream_blocks() {
    let text = "Title: MIPS Encoding Reference\nURL: https://student.cs.uwaterloo.ca/~isg/res/mips/opcodes\nPublished: N/A\nAuthor: N/A\nHighlights:\n## Instruction Encodings\n\nEach MIPS instruction is one word.\n\n---\n\nTitle: Second\nURL: https://two.example/\nText: Body text.";
    let body = format!(
        "event: message\ndata: {}\n\n",
        json!({"result":{"content":[{"type":"text","text":text}]},"jsonrpc":"2.0","id":1})
    );
    let results = exa_results(&mcp_result(&body).unwrap(), 8);
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["title"], "MIPS Encoding Reference");
    assert_eq!(
        results[0]["snippet"],
        "## Instruction Encodings Each MIPS instruction is one word."
    );
    assert_eq!(results[1]["url"], "https://two.example/");
    assert_eq!(results[1]["snippet"], "Body text.");
}

#[test]
fn a_refused_tool_call_is_an_error_with_its_reason() {
    let quota = r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"free quota used up"}]}}"#;
    let refused = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"unknown tool"}}"#;
    assert_eq!(
        mcp_result(quota).unwrap_err().to_string(),
        "free quota used up"
    );
    assert_eq!(mcp_result(refused).unwrap_err().to_string(), "unknown tool");
}

#[test]
fn a_long_snippet_is_cut_at_a_character_boundary() {
    let long = "é".repeat(SNIPPET_CHARS + 50);
    let clipped = snippet(&long);
    assert_eq!(clipped.chars().count(), SNIPPET_CHARS + 1);
    assert!(clipped.ends_with('…'));
}

#[test]
fn duckduckgo_is_skipped_while_it_blocks_this_machine() {
    let blocked = Pause::default();
    assert!(blocked.remaining().is_none());
    blocked.start();
    assert!(blocked.remaining().is_some_and(|left| left <= DDG_PAUSE));
}

#[tokio::test]
#[ignore = "explicit live check of the keyless engines"]
async fn the_keyless_chain_answers_live() {
    let client = http_client().unwrap();
    let query = "MIPS instruction encoding";
    for engine in [Engine::Parallel, Engine::Exa, Engine::DuckDuckGo] {
        let results = engine.run(&client, query, 5).await;
        println!("{}: {:?}", engine.name(), results.map(|found| found.len()));
    }
    let answer = search(&client, query, 5).await.unwrap();
    println!("chain: {} from {}", answer["count"], answer["backend"]);
    assert!(answer["count"].as_u64().unwrap() > 0);
}
