use super::*;

#[test]
fn model_router_chat_reads_bounded_grade_from_text_media() {
    for (before, after, wanted) in [(0, 16 << 10, "top"), (16 << 10, 0, "top"), (0, 1 << 20, "cheap")] {
        let grade = format!("{}4{}", " ".repeat(before), " ".repeat(after));
        let mock = Mock::start(vec![
            completion("judge-text-media", &grade, 3, 1),
            completion("answer", "ok", 7, 3),
        ]);
        let mut service = setup(&mock, "");
        import_and_restart(&mut service);
        let reply = chat(&service, LEGACY_KEY, "smart");
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(sent(&mock), ["up-judge".to_owned(), format!("up-{wanted}")]);
        assert_eq!(header(&reply.head, "x-ck-routed-model").as_deref(), Some(wanted));
    }
}
