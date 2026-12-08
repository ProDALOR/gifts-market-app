use super::*;
#[actix_web::test]
async fn gift_floor_warms_up_without_live_fallback_and_rest_ws_keep_quotes_live() {
    let (state, runtime, peer, stop) = setup().await;
    let mut page = slug_page(3);
    page.cursor = "delay-policy".into();
    let mut bid = w::Order {
        id: "live-bid".into(),
        book: Some(book()),
        mode: w::OrderMode::Bid as i32,
        quantity: "3".into(),
        price: "1".into(),
        ..Default::default()
    };
    bid.observed_at_ms = 1800000000123;
    page.entities.push(w::Entity {
        entity: Some(w::entity::Entity::Order(bid)),
    });
    peer.page.send_replace(page);
    checkpoint(&runtime, "delay-policy").await;
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(state))
            .configure(configure),
    )
    .await;
    let query = serde_json::json!({"target":{"kind":"gift_attributes","collection_id":"tg.gift.123","traits":{"model":"model","backdrop":"b"}},"currency_id":"GRAM","strategies":["gift_floor","ask_floor","best_bid"]});
    let rest: serde_json::Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/valuations/query")
            .set_json(&query)
            .to_request(),
    )
    .await;
    assert_eq!(rest["results"][0]["error"]["code"], "not_enough_data");
    assert_eq!(rest["results"][0]["error"]["retry_after_ms"], 5000);
    assert!(rest["results"][1]["data"]["value"].is_string());
    assert_eq!(rest["results"][2]["data"]["best"]["value"], "1");
    let web_dir = peer._directory.path().join("web");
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
        serde_json::json!({"type":"request","id":"cold","method":"valuation.query","params":query}),
    )
    .await;
    assert_eq!(
        bid_filters::frame(&mut socket, "cold", "result").await["data"]["results"],
        rest["results"]
    );
    advance_valuation_refresh().await;
    let rest: serde_json::Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/valuations/query")
            .set_json(&query)
            .to_request(),
    )
    .await;
    assert_eq!(rest["results"][0]["data"]["final_mark"]["value"], "6");
    assert!(rest["results"][0].get("error").is_none());
    bid_filters::send(
        &mut socket,
        serde_json::json!({"type":"request","id":"warm","method":"valuation.query","params":query}),
    )
    .await;
    assert_eq!(
        bid_filters::frame(&mut socket, "warm", "result").await["data"]["results"],
        rest["results"]
    );
    socket.close(None).await.unwrap();
    api_stop.cancel();
    job.await.unwrap().unwrap();
    stop.cancel();
    runtime.shutdown().await.unwrap();
}
#[actix_web::test]
async fn floor_reads_and_watches_share_collection_scoped_snapshots() {
    let (state, runtime, peer, stop) = setup().await;
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(state))
            .configure(configure),
    )
    .await;
    let query = serde_json::json!({"currency_id":"GRAM","strategies":["catalog_floor"],"target":{"kind":"catalog","collection_ids":["tg.gift.123"],"details":{"collection_id":"tg.gift.123","pair":null}}});
    let response = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/valuations/query")
            .set_json(&query)
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let rest: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(
        rest["results"][0]["data"]["collections"][0]["floor"]["value"],
        "1.000000001"
    );
    for field in ["revision", "sync", "cursor"] {
        assert!(rest.get(field).is_none());
    }
    let web_dir = peer._directory.path().join("web");
    std::fs::create_dir_all(&web_dir).unwrap();
    std::fs::write(web_dir.join("index.html"), "<html></html>").unwrap();
    let server = api_server(&runtime, web_dir);
    let address = server.local_addr().unwrap();
    let api_stop = CancellationToken::new();
    let job = tokio::spawn(server.run(api_stop.child_token()));
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/ws"))
        .await
        .unwrap();
    bid_filters::send(
        &mut socket,
        serde_json::json!({"type":"valuation.watch","id":"prices","params":query}),
    )
    .await;
    let ws = bid_filters::frame(&mut socket, "prices", "valuation.snapshot").await["data"].clone();
    assert!(rest.get("evaluated_at").unwrap().is_string());
    assert!(rest["results"][0]["data"]["collections"][0]["evaluated_at"].is_string());
    assert_eq!(rest["target"], ws["target"]);
    assert_eq!(rest["results"], ws["results"]);
    peer.page.send_replace(page("2"));
    // Exercise the real timer in HTTP worker runtimes, not the fixture clock.
    let changed = bid_filters::frame_with_timeout(
        &mut socket,
        "prices",
        "valuation.snapshot",
        Duration::from_secs(65),
    )
    .await;
    assert_eq!(
        changed["data"]["results"][0]["data"]["collections"][0]["floor"]["value"],
        "2"
    );
    bid_filters::send(
        &mut socket,
        serde_json::json!({"type":"cancel","id":"prices"}),
    )
    .await;
    let mut invalid = query.clone();
    invalid["target"]["collection_ids"] = serde_json::json!(["tg.gift.123", "tg.gift.123"]);
    assert_eq!(
        test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/valuations/query")
                .set_json(&invalid)
                .to_request()
        )
        .await
        .status(),
        400
    );
    bid_filters::send(
        &mut socket,
        serde_json::json!({"type":"valuation.watch","id":"prices","params":invalid}),
    )
    .await;
    assert_eq!(
        bid_filters::frame(&mut socket, "prices", "error").await["error"]["code"],
        "invalid_query"
    );
    socket.close(None).await.unwrap();
    api_stop.cancel();
    job.await.unwrap().unwrap();
    stop.cancel();
    runtime.shutdown().await.unwrap();
}
#[actix_web::test]
async fn target_strategies_share_rest_and_websocket_results_and_keep_partial_failures() {
    let (state, runtime, peer, stop) = setup().await;
    let mut data = page("3");
    data.cursor = "target-valuations".into();
    let base = data
        .entities
        .iter()
        .find_map(|entity| match &entity.entity {
            Some(w::entity::Entity::Order(row)) => Some(row.clone()),
            _ => None,
        })
        .unwrap();
    for i in 0..3 {
        let mut row = base.clone();
        row.id = format!("execution-{i}");
        row.item_id = Some(format!("executed-gift-{i}"));
        row.mode = 3;
        row.price = ((i + 1) * 10).to_string();
        row.executed_at_ms = Some(
            "2026-01-10T00:00:00Z"
                .parse::<jiff::Timestamp>()
                .unwrap()
                .as_millisecond()
                + i as i64,
        );
        data.entities.push(w::Entity {
            entity: Some(w::entity::Entity::Order(row)),
        });
    }
    peer.page.send_replace(data);
    tokio::time::timeout(Duration::from_secs(3), async {
        while runtime.reads.handle().reader().cursor().unwrap() != "target-valuations" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(state))
            .configure(configure),
    )
    .await;
    let q = serde_json::json!({"target":{"kind":"selection","collection_id":"tg.gift.123","criteria":{}},"currency_id":"GRAM","strategies":["ask_floor","execution_mean","execution_median","gift_floor"],"period":{"from":"2026-01-01T00:00:00Z","until":"2026-02-01T00:00:00Z"}});
    let response = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/valuations/query")
            .set_json(&q)
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let mut rest: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(rest["results"][0]["data"]["value"], "3");
    for index in [1, 2] {
        assert_eq!(rest["results"][index]["data"]["price"]["value"], "20");
        assert_eq!(rest["results"][index]["data"]["evidence"]["gifts"], 3);
    }
    assert_eq!(rest["results"][3]["error"]["code"], "unsupported_target");
    assert!(rest.get("revision").is_none());
    assert!(rest.get("sync").is_none());
    let web_dir = peer._directory.path().join("web");
    std::fs::create_dir_all(&web_dir).unwrap();
    std::fs::write(web_dir.join("index.html"), "<html></html>").unwrap();
    let server = api_server(&runtime, web_dir);
    let address = server.local_addr().unwrap();
    let api_stop = CancellationToken::new();
    let job = tokio::spawn(server.run(api_stop.child_token()));
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/ws"))
        .await
        .unwrap();
    bid_filters::send(
        &mut socket,
        serde_json::json!({"type":"request","id":"target-1","method":"valuation.query","params":q}),
    )
    .await;
    let mut ws = bid_filters::frame(&mut socket, "target-1", "result").await["data"].clone();
    rest.as_object_mut().unwrap().remove("evaluated_at");
    ws.as_object_mut().unwrap().remove("evaluated_at");
    assert_eq!(rest, ws);
    bid_filters::send(
        &mut socket,
        serde_json::json!({"type":"valuation.watch","id":"target-live","params":q}),
    )
    .await;
    let mut initial =
        bid_filters::frame(&mut socket, "target-live", "valuation.snapshot").await["data"].clone();
    initial.as_object_mut().unwrap().remove("evaluated_at");
    assert_eq!(rest, initial);
    let mut changed = peer.page.borrow().clone();
    changed.cursor = "history-backfill".into();
    let mut execution = base;
    execution.id = "execution-3".into();
    execution.item_id = Some("executed-gift-3".into());
    execution.mode = 3;
    execution.price = "100".into();
    execution.executed_at_ms = Some(
        "2026-01-15T00:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond(),
    );
    changed.entities.push(w::Entity {
        entity: Some(w::entity::Entity::Order(execution)),
    });
    peer.page.send_replace(changed);
    let updated = bid_filters::frame_with_timeout(
        &mut socket,
        "target-live",
        "valuation.snapshot",
        Duration::from_secs(65),
    )
    .await;
    assert_eq!(
        updated["data"]["results"][1]["data"]["price"]["value"],
        "40"
    );
    assert_eq!(
        updated["data"]["results"][2]["data"]["price"]["value"],
        "25"
    );
    assert_eq!(
        updated["data"]["results"][3]["error"]["code"],
        "unsupported_target"
    );
    bid_filters::send(
        &mut socket,
        serde_json::json!({"type":"cancel","id":"target-live"}),
    )
    .await;
    let mut invalid = q.clone();
    invalid.as_object_mut().unwrap().remove("period");
    assert_eq!(
        test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/valuations/query")
                .set_json(&invalid)
                .to_request()
        )
        .await
        .status(),
        400
    );
    socket.close(None).await.unwrap();
    api_stop.cancel();
    job.await.unwrap().unwrap();
    stop.cancel();
    runtime.shutdown().await.unwrap();
}

struct SlugResolver;
impl market_gifts::GiftResolver for SlugResolver {
    fn resolve<'a>(
        &'a self,
        slug: &'a market_gifts::GiftSlug,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        market_gifts::TelegramGiftDetails,
                        market_gifts::GiftResolutionError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            Ok(market_gifts::TelegramGiftDetails {
                id: "telegram-unlisted".into(),
                slug: slug.clone(),
                number: slug.number(),
                collection: market_gifts::TelegramGiftId::new(123).unwrap(),
                model: market_gifts::TelegramDocumentId::new(456).unwrap(),
                backdrop: Some(789),
                pattern: None,
            })
        })
    }
}
#[actix_web::test]
async fn unlisted_slug_facts_are_shared_by_rest_websocket_queries_and_watches() {
    let (state, runtime, peer, stop) = setup().await;
    let mut page = slug_page(3);
    page.cursor = "external-slugs".into();
    for row in &mut page.entities {
        match row.entity.as_mut() {
            Some(w::entity::Entity::ItemType(item)) => {
                item.aliases = vec![w::ExternalId {
                    namespace: "tg".into(),
                    id: "123".into(),
                }]
            }
            Some(w::entity::Entity::AttributeOption(option))
                if option.id == "model" || option.id == "b" =>
            {
                option.aliases = vec![w::ExternalId {
                    namespace: "tg".into(),
                    id: if option.id == "model" { "456" } else { "789" }.into(),
                }]
            }
            _ => {}
        }
    }
    peer.page.send_replace(page);
    checkpoint(&runtime, "external-slugs").await;
    advance_valuation_refresh().await;
    runtime
        .valuation
        .set_gift_resolver(Arc::new(SlugResolver))
        .unwrap();
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(state))
            .configure(configure),
    )
    .await;
    let query = gift_query(serde_json::json!("https://t.me/nft/Gift-14029"), "GRAM");
    let response = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/valuations/query")
            .set_json(&query)
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), 200);
    let rest: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(rest["target"]["gift"]["id"], "telegram-unlisted");
    assert_eq!(rest["target"]["gift"]["number"], 14029);
    assert_eq!(rest["results"][0]["data"]["final_mark"]["value"], "6");
    let web_dir = peer._directory.path().join("web");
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
        serde_json::json!({"type":"request","id":"slug","method":"valuation.query","params":query}),
    )
    .await;
    let ws = bid_filters::frame(&mut socket, "slug", "result").await;
    assert_eq!(rest["target"], ws["data"]["target"]);
    assert_eq!(rest["results"], ws["data"]["results"]);
    bid_filters::send(
        &mut socket,
        serde_json::json!({"type":"valuation.watch","id":"watch","params":query}),
    )
    .await;
    let ws = bid_filters::frame(&mut socket, "watch", "valuation.snapshot").await;
    assert_eq!(rest["target"], ws["data"]["target"]);
    assert_eq!(rest["results"], ws["data"]["results"]);
    bid_filters::send(
        &mut socket,
        serde_json::json!({"type":"cancel","id":"watch"}),
    )
    .await;
    socket.close(None).await.unwrap();
    api_stop.cancel();
    job.await.unwrap().unwrap();
    stop.cancel();
    runtime.shutdown().await.unwrap();
}

#[actix_web::test]
async fn batch_valuation_has_matching_rest_ws_results_and_independent_errors() {
    let (state, runtime, peer, stop) = setup().await;
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(state))
            .configure(configure),
    )
    .await;
    let query = serde_json::json!({"currency_id":"GRAM","strategies":["ask_floor"],"target":{"kind":"selection","collection_id":"tg.gift.123","criteria":{}}});
    let mut bad = query.clone();
    bad["strategies"] = serde_json::json!(["unknown"]);
    let params = serde_json::json!({"queries":[query,bad,query]});
    let response = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/valuations/batch")
            .set_json(&params)
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let rest: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(rest["results"].as_array().unwrap().len(), 3);
    assert_eq!(rest["results"][1]["error"]["code"], "invalid_query");
    assert_eq!(
        rest["results"][0]["data"]["results"][0]["data"]["value"],
        "1.000000001"
    );
    assert!(rest["results"][0]["data"]["results"][0]["revision"].is_string());
    let web_dir = peer._directory.path().join("batch-web");
    std::fs::create_dir_all(&web_dir).unwrap();
    std::fs::write(web_dir.join("index.html"), "<html></html>").unwrap();
    let server = api_server(&runtime, web_dir);
    let address = server.local_addr().unwrap();
    let api_stop = CancellationToken::new();
    let job = tokio::spawn(server.run(api_stop.child_token()));
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/ws"))
        .await
        .unwrap();
    bid_filters::send(&mut socket, serde_json::json!({"type":"request","id":"batch","method":"valuation.batch","params":params})).await;
    let ws = bid_filters::frame(&mut socket, "batch", "result").await;
    assert_eq!(ws["method"], "valuation.batch");
    for index in [0, 2] {
        assert_eq!(
            ws["data"]["results"][index]["data"]["results"],
            rest["results"][index]["data"]["results"]
        );
        assert_eq!(
            ws["data"]["results"][index]["data"]["target"],
            rest["results"][index]["data"]["target"]
        );
    }
    assert_eq!(ws["data"]["results"][1], rest["results"][1]);
    assert_eq!(
        test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/valuations/batch")
                .set_json(serde_json::json!({"queries":[]}))
                .to_request()
        )
        .await
        .status(),
        400
    );
    socket.close(None).await.unwrap();
    api_stop.cancel();
    job.await.unwrap().unwrap();
    stop.cancel();
    runtime.shutdown().await.unwrap();
}

#[actix_web::test]
async fn best_bid_quotes_share_rest_batch_and_websocket_contracts() {
    let (state, runtime, peer, stop) = setup().await;
    let mut page = slug_page(3);
    let predicate = |value: w::attribute_value::Value| w::AttributePredicate {
        predicate: Some(w::attribute_predicate::Predicate::Eq(w::AttributeValue {
            value: Some(value),
        })),
    };
    for (id, price, model, backdrop, number) in [
        ("collection-bid", "3", None, None, None),
        ("model-bid", "4", Some("model"), None, None),
        ("pair-bid", "5", Some("model"), Some("b"), None),
        ("number-bid", "9", Some("model"), Some("b"), Some(123)),
        ("wrong-backdrop", "999", Some("model"), Some("base"), None),
    ] {
        let mut order = w::Order {
            id: id.into(),
            book: Some(book()),
            mode: w::OrderMode::Bid as i32,
            price: price.into(),
            quantity: "2".into(),
            ..Default::default()
        };
        for (key, value) in [("tg.model", model), ("tg.backdrop", backdrop)] {
            if let Some(value) = value {
                order.attributes.insert(
                    key.into(),
                    predicate(w::attribute_value::Value::OptionId(value.into())),
                );
            }
        }
        if let Some(number) = number {
            order.attributes.insert(
                "tg.number".into(),
                predicate(w::attribute_value::Value::Integer(number)),
            );
        }
        page.entities.push(w::Entity {
            entity: Some(w::entity::Entity::Order(order)),
        });
    }
    peer.page.send_replace(page);
    wait_slug(&state).await;
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(state))
            .configure(configure),
    )
    .await;
    let query = serde_json::json!({"target":{"kind":"gift","gift":"Gift-123"},"currency_id":"GRAM","strategies":["gift_floor","best_bid"]});
    let rest: serde_json::Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/valuations/query")
            .set_json(&query)
            .to_request(),
    )
    .await;
    let quote = &rest["results"][1];
    assert_eq!(quote["strategy"], "best_bid");
    let data = &quote["data"];
    assert_eq!(data["best"]["value"], "9");
    assert_eq!(data["best"]["order"]["id"], "number-bid");
    assert_eq!(data["best"]["order"]["quantity"], 2);
    for (scope, value) in [
        ("collection", "3"),
        ("model", "4"),
        ("backdrop", "3"),
        ("model_backdrop", "5"),
    ] {
        assert_eq!(data["references"][scope]["value"], value);
    }
    assert!(data["references"].get("pattern").is_none());
    assert!(data["best"].get("count").is_none());
    let discovery: serde_json::Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::get()
            .uri("/valuations/strategies")
            .to_request(),
    )
    .await;
    let metadata = discovery
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "best_bid")
        .unwrap();
    assert_eq!(metadata["purpose"], "quote");
    assert_eq!(metadata["revision"], quote["revision"]);
    assert_eq!(metadata["display"]["fields"][0]["id"], "best");
    let guide = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/valuations/strategies/best_bid/documentation")
            .to_request(),
    )
    .await;
    assert_eq!(guide.status(), 200);
    let batch: serde_json::Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/valuations/batch")
            .set_json(serde_json::json!({"queries":[query.clone(), query.clone()]}))
            .to_request(),
    )
    .await;
    for item in batch["results"].as_array().unwrap() {
        assert_eq!(item["data"]["results"], rest["results"]);
    }
    let web_dir = peer._directory.path().join("web");
    std::fs::create_dir_all(&web_dir).unwrap();
    std::fs::write(web_dir.join("index.html"), "fixture").unwrap();
    let server = api_server(&runtime, web_dir);
    let address = server.local_addr().unwrap();
    let api_stop = CancellationToken::new();
    let job = tokio::spawn(server.run(api_stop.child_token()));
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/ws"))
        .await
        .unwrap();
    bid_filters::send(&mut socket, serde_json::json!({"type":"request","method":"valuation.query","id":"quote","params":query})).await;
    let frame = bid_filters::frame(&mut socket, "quote", "result").await;
    assert_eq!(frame["data"]["target"], rest["target"]);
    assert_eq!(frame["data"]["results"], rest["results"]);
    bid_filters::send(
        &mut socket,
        serde_json::json!({"type":"valuation.watch","id":"bid-watch","params":query}),
    )
    .await;
    let frame = bid_filters::frame(&mut socket, "bid-watch", "valuation.snapshot").await;
    assert_eq!(frame["data"]["results"], rest["results"]);
    bid_filters::send(
        &mut socket,
        serde_json::json!({"type":"cancel","id":"bid-watch"}),
    )
    .await;
    socket.close(None).await.unwrap();
    api_stop.cancel();
    job.await.unwrap().unwrap();
    stop.cancel();
    runtime.shutdown().await.unwrap();
}
