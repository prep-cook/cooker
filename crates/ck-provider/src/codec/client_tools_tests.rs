use super::*;

fn tools(declared: &[(&str, &str)]) -> ClientTools {
    let mut tools = ClientTools::default();
    for &(namespace, name) in declared {
        let namespace = tools.namespace(namespace);
        tools.add(&namespace, name.to_owned(), false, 0);
    }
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
fn numbers_fill_the_lowest_gap_of_each_length() {
    // Plain names keep their spelling, so these leave only 4 and 13 free below 14.
    let mut declared: Vec<(&str, &str)> = vec![("", "a__b")];
    let plain: Vec<String> = [2, 3, 5, 6, 7, 8, 9, 10, 11, 12]
        .map(|number| format!("a__b_{number}"))
        .to_vec();
    declared.extend(plain.iter().map(|name| ("", name.as_str())));
    declared.extend([("", "a__b_04"), ("a", "b"), ("a__", "b"), ("a", "a__b")]);
    let tools = tools(&declared);
    assert_eq!(names(&tools)[plain.len() + 2..], ["a__b_4", "a__b_13", "a__b_14"]);
    assert_eq!(tools.wire("a__", "a__b"), "a__b_15");
}

#[test]
fn many_tools_of_one_long_namespace_are_named() {
    let long = "n".repeat(500_000);
    let mut tools = ClientTools::default();
    let namespace = tools.namespace(&long);
    // The same 64 characters end every one of the long names.
    let tail = "t".repeat(70);
    for i in 0..40_000 {
        tools.add(&namespace, format!("{i}{tail}"), false, 0);
        tools.add(&namespace, format!("{i}{tail}"), false, 0);
    }
    tools.name();
    let names = names(&tools);
    assert_eq!(names.len(), 40_000);
    assert_eq!(names[0], format!("_{}", "t".repeat(63)));
    assert_eq!(names[1], format!("_{}_2", "t".repeat(61)));
    assert_eq!(names[39_999], format!("_{}_40000", "t".repeat(57)));
    for _ in 0..40_000 {
        assert_eq!(tools.wire("", &tail), tail);
        assert_eq!(tools.wire("gone", &tail), format!("_{}_40001", "t".repeat(57)));
    }
    assert!(tools.iter().all(|tool| Arc::ptr_eq(&tool.namespace, &namespace.0)));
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
