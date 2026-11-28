use super::*;
#[actix_web::test]
async fn activity_rest_and_ws_share_queries_resume_and_reset_without_bootstrap_events() {
    let (state, runtime, peer, stop) = setup().await;
    checkpoint(&runtime, "checkpoint.1.000000001").await;
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(state))
            .configure(configure),
    )
    .await;
    let query = serde_json::json!({"include_valuation":false});
    let initial: serde_json::Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/feed/query")
            .set_json(&query)
            .to_request(),
    )
    .await;
    assert_eq!(initial["events"], serde_json::json!([]));
    let web_dir = peer._directory.path().join("feed-web");
    std::fs::create_dir_all(&web_dir).unwrap();
    std::fs::write(web_dir.join("index.html"), "fixture").unwrap();
    let server = api_server(&runtime, web_dir);
    let address = server.local_addr().unwrap();
    let api_stop = CancellationToken::new();
    let job = tokio::spawn(server.run(api_stop.child_token()));
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/ws"))
        .await
        .unwrap();
    bid_filters::send(
        &mut socket,
        serde_json::json!({"type":"request","id":"feed.read","method":"feed.query","params":query}),
    )
    .await;
    let response = bid_filters::frame(&mut socket, "feed.read", "result").await;
    assert_eq!(response["data"], initial);
    bid_filters::send(&mut socket,serde_json::json!({"type":"feed.watch","id":"activity","params":{"include_valuation":false,"after":initial["cursor"]}})).await;
    let response = bid_filters::frame(&mut socket, "activity", "feed.snapshot").await;
    assert_eq!(response["data"]["events"], serde_json::json!([]));
    peer.page.send_replace(page("2"));
    let events = bid_filters::frame(&mut socket, "activity", "feed.events").await;
    assert_eq!(events["data"]["events"][0]["kind"], "repriced");
    assert_eq!(events["data"]["events"][0]["previous_price"], "1.000000001");
    assert_eq!(events["data"]["events"][0]["order"]["price"], "2");
    let cursor = events["data"]["cursor"].clone();
    bid_filters::send(
        &mut socket,
        serde_json::json!({"type":"cancel","id":"activity"}),
    )
    .await;
    bid_filters::send(&mut socket,serde_json::json!({"type":"feed.watch","id":"resumed","params":{"include_valuation":false,"after":cursor}})).await;
    assert_eq!(
        bid_filters::frame(&mut socket, "resumed", "feed.snapshot").await["data"]["events"],
        serde_json::json!([])
    );
    peer.page.send_replace(page("3"));
    assert_eq!(
        bid_filters::frame(&mut socket, "resumed", "feed.events").await["data"]["events"][0]["order"]
            ["price"],
        "3"
    );
    // A validly encoded cursor from a different process/dataset is a restart, not an empty result.
    let response = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/feed/query")
            .set_json(serde_json::json!({"after":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}))
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), 409);
    let response = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/feed/query")
            .set_json(serde_json::json!({"limit":101}))
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), 400);
    socket.close(None).await.unwrap();
    api_stop.cancel();
    job.await.unwrap().unwrap();
    stop.cancel();
    runtime.shutdown().await.unwrap();
}
