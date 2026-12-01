use super::*;

fn shared_trait_page() -> w::Page {
    let mut page = page("4");
    let order = page
        .entities
        .iter()
        .find_map(|entity| match &entity.entity {
            Some(w::entity::Entity::Order(order)) => Some(order.clone()),
            _ => None,
        })
        .unwrap();
    for (id, backdrop, symbol) in [
        (456, "Black", "Crown"),
        (789, "Black", "Crown"),
        (999, "Blue", "Crown"),
    ] {
        let mut item = w::ItemType {
            id: format!("tg.gift.{id}"),
            name: format!("Gift {id}"),
            quantity_step: "1".into(),
            aliases: vec![w::ExternalId {
                namespace: "tg".into(),
                id: id.to_string(),
            }],
            ..Default::default()
        };
        let mut order = order.clone();
        order.id = format!("order-{id}");
        order.item_id = Some(id.to_string());
        order
            .book
            .as_mut()
            .unwrap()
            .item_type_id
            .clone_from(&item.id);
        for (attribute, name) in [("tg.backdrop", backdrop), ("tg.pattern", symbol)] {
            let option_id = format!("{attribute}.{id}");
            page.entities.push(w::Entity {
                entity: Some(w::entity::Entity::AttributeOption(w::AttributeOption {
                    id: option_id.clone(),
                    name: name.into(),
                    attribute_id: attribute.into(),
                    aliases: vec![w::ExternalId {
                        namespace: "name".into(),
                        id: name.into(),
                    }],
                    ..Default::default()
                })),
            });
            item.attributes.insert(
                attribute.into(),
                w::AttributeRule {
                    allowed_values: Some(w::AllowedAttributeValues {
                        ids: vec![option_id.clone()],
                    }),
                    ..Default::default()
                },
            );
            order.attributes.insert(
                attribute.into(),
                w::AttributePredicate {
                    predicate: Some(w::attribute_predicate::Predicate::Eq(w::AttributeValue {
                        value: Some(w::attribute_value::Value::OptionId(option_id)),
                    })),
                },
            );
        }
        page.entities.extend([
            w::Entity {
                entity: Some(w::entity::Entity::ItemType(item)),
            },
            w::Entity {
                entity: Some(w::entity::Entity::Order(order)),
            },
        ]);
    }
    page
}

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

    peer.page.send_replace(shared_trait_page());
    bid_filters::frame(&mut socket, "resumed", "feed.events").await;
    let filters = serde_json::json!({
        "include_valuation": false,
        "filters": {"backdrops": ["@name:Black"], "patterns": ["@name:Crown"]}
    });
    let shared: serde_json::Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/feed/query")
            .set_json(&filters)
            .to_request(),
    )
    .await;
    let mut collections: Vec<_> = shared["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["order"]["book"]["collection_id"].as_str().unwrap())
        .collect();
    collections.sort_unstable();
    assert_eq!(collections, ["tg.gift.456", "tg.gift.789"]);
    bid_filters::send(
        &mut socket,
        serde_json::json!({"type":"feed.watch","id":"shared","params":filters}),
    )
    .await;
    let watched = bid_filters::frame(&mut socket, "shared", "feed.snapshot").await;
    assert_eq!(watched["data"], shared);

    socket.close(None).await.unwrap();
    api_stop.cancel();
    job.await.unwrap().unwrap();
    stop.cancel();
    runtime.shutdown().await.unwrap();
}
