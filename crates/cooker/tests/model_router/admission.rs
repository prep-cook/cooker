use super::*;

#[test]
#[cfg_attr(not(debug_assertions), ignore = "needs the debug save gate")]
fn model_router_admission_survives_a_zero_balance_and_a_held_or_failed_save() {
    for fault in [false, true] {
        let mock = Mock::start(vec![
            completion("judge", "4", 3, 1),
            Reply::Sse {
                events: vec![mock::usage_chunk(4, 2, 6)],
                hold_before: None,
                truncate: true,
            },
            Reply::Sse {
                events: vec![mock::chunk("answer", true), mock::usage_chunk(3, 1, 4), "[DONE]".into()],
                hold_before: Some(0),
                truncate: false,
            },
        ]);
        let mut service = setup(&mock, "");
        service.limit(CLIENT_KEY, 10);
        import_and_restart(&mut service);
        let initial = service.revision();
        if fault {
            service.make_root_read_only(true);
        } else {
            service.block_saves();
        }
        let reply = std::thread::scope(|scope| {
            let call = scope.spawn(|| {
                let request = json!({"model":"smart","stream":true,"messages":[{"role":"user","content":"hi"}]});
                post(service.port, Some(CLIENT_KEY), &request.to_string())
            });
            mock.wait_for_requests(3);
            let attempts = service.wait_lines("demo", 2);
            assert_eq!(charge(&attempts[0]).1, 4);
            assert_eq!(charge(&attempts[1]).1, 6);
            if fault {
                service.wait_probe(503, WAIT);
            }
            let denied = http::post_incomplete(service.port, CLIENT_KEY);
            let (status, code) = if fault {
                (503, "quota_storage_unavailable")
            } else {
                (429, "insufficient_quota")
            };
            http::assert_error(&denied, status, code);
            assert_eq!(service.saved_remaining(), 10, "disk has not caught up");
            mock.release();
            call.join().unwrap()
        });
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert!(reply.body.contains(r#""content":"answer""#), "{}", reply.body);
        assert!(reply.body.contains("data: [DONE]"), "{}", reply.body);
        assert_eq!(sent(&mock), ["up-judge", "up-top", "up-cheap"]);
        // Only an attempt's line names a route; the refused probes above wrote lines of their own.
        let attempts: Vec<_> = service
            .wait_lines("demo route=", 3)
            .iter()
            .map(|line| charge(line))
            .collect();
        assert_eq!(
            attempts.iter().map(|(_, charge, _)| *charge).collect::<Vec<_>>(),
            [4, 6, 4]
        );
        if fault {
            service.make_root_read_only(false);
        } else {
            service.allow_saves();
        }
        service.wait_saved_remaining(0);
        assert!(service.revision() > initial);
        assert!(service.terminate().success(), "{}", service.log());
        service.start();
        http::assert_error(
            &http::post_incomplete(service.port, CLIENT_KEY),
            429,
            "insufficient_quota",
        );
        assert_eq!(service.saved_remaining(), 0);
        assert_eq!(mock.seen().len(), 3);
    }
}
