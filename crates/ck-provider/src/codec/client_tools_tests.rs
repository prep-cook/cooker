use super::*;

fn tools(declared: &[(&str, &str)]) -> ClientTools {
    let mut tools = ClientTools {
        tools: declared
            .iter()
            .map(|&(namespace, name)| ClientTool {
                wire: String::new(),
                name: name.to_owned(),
                namespace: namespace.to_owned(),
                custom: false,
                declaration: 0,
            })
            .collect(),
    };
    tools.name();
    tools
}

fn names(tools: &ClientTools) -> Vec<&str> {
    tools.iter().map(|tool| tool.wire.as_str()).collect()
}

#[test]
fn names_are_unique_and_the_plain_ones_stay() {
    let tools = tools(&[
        ("a", "b__c"),
        ("a__b", "c"),
        ("mcp__docs__", "find"),
        ("x", "mcp__find"),
        ("y", "mcp__find"),
        ("", "a__b__c"),
        ("web.docs", "read page"),
        ("1", "go"),
    ]);
    assert_eq!(
        names(&tools),
        [
            "a__b__c_2",
            "a__b__c_3",
            "mcp__docs__find",
            "mcp__find",
            "mcp__find_2",
            "a__b__c",
            "web_docs__read_page",
            "_1__go",
        ]
    );
    for tool in tools.iter() {
        assert_eq!(tools.wire(&tool.namespace, &tool.name), tool.wire);
        let back = tools.by_wire(&tool.wire).unwrap();
        assert_eq!((&back.namespace, &back.name), (&tool.namespace, &tool.name));
    }
    // A call of a tool that is no longer declared takes no declared tool's name.
    assert_eq!(tools.wire("a", "b__c__"), "a__b__c__");
    assert_eq!(tools.wire("z", "mcp__find"), "mcp__find_3");
    assert_eq!(tools.wire("", "gone"), "gone");
}

#[test]
fn long_names_keep_their_end_within_the_limit() {
    let long = "n".repeat(80);
    let tools = tools(&[(&long, "first"), (&long, "second"), (&format!("{long}x"), "first")]);
    let names = names(&tools);
    assert!(
        names.iter().all(|name| name.len() == 64 && name.starts_with('_')),
        "{names:?}"
    );
    assert!(names[0].ends_with("n__first") && names[1].ends_with("n__second"));
    assert!(names[2].ends_with("nx__first"));
}

#[test]
fn custom_input_is_read_out_of_any_split() {
    let read = |fragments: &[&str]| {
        let mut input = CustomInput::default();
        fragments
            .iter()
            .map(|fragment| input.push(fragment))
            .collect::<String>()
    };
    let whole = r#"{"input":"a\n\"b\" \u4f60好"}"#;
    assert_eq!(read(&[whole]), "a\n\"b\" 你好");
    let split: Vec<String> = whole.chars().map(String::from).collect();
    let split: Vec<&str> = split.iter().map(String::as_str).collect();
    assert_eq!(read(&split), "a\n\"b\" 你好");
    assert_eq!(read(&[r#"{"inp"#, r#"ut":""}"#]), "");
    // Arguments without the wrapper are the input themselves.
    assert_eq!(read(&["*** Begin", " Patch"]), "*** Begin Patch");
    assert_eq!(read(&[r#"{"pat"#, r#"ch":"x"}"#]), r#"{"patch":"x"}"#);
    // Input already sent is not sent again when more members follow it.
    assert_eq!(read(&[r#"{"input":"x","#, r#""y":1}"#]), "x");
}
