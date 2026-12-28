use super::*;

#[tokio::test]
async fn usd_disconnect_charges_the_final_report_once() {
    let upstream = held(Some(CHAT.opening), CHAT.ending).await;
    let service = service(&CHAT, &upstream).await;
    super::chat_rejection::usd_limit(&service.rt, "1", "{match: '*', input: 1, output: 2}");
    let mut client = service
        .send(METERED, (CHAT.path)(true), "", &streaming(CHAT.body, true))
        .await;
    read_until(&mut client, "hi").await;
    tokio::time::pause();
    drop(client);
    tokio::time::sleep(SECOND).await;
    tokio::time::resume();
    upstream.finish.notify_one();
    let rt = service.rt.clone();
    let (record, outcomes, charged) = service.ended("USD disconnect").await;
    assert_client_left("USD disconnect", &record, &outcomes, 7);
    let days = chrono::NaiveDate::MIN..=chrono::NaiveDate::MAX;
    assert_eq!(charged, 11_000);
    assert_eq!(rt.costs.report(days, Group::ClientKey)["key-2"].cost_nano_usd, charged);
}
