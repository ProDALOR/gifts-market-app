use market_links::{ShareDestination, Target};
#[test]
fn targets_use_the_same_queries_launches_and_inline_text_as_the_gui() {
    let fixtures: serde_json::Value = serde_json::from_str(include_str!("targets.json")).unwrap();
    let origin = url::Url::parse("https://app.example/").unwrap();
    for f in fixtures.as_array().unwrap() {
        let query = f["query"].as_str().unwrap();
        let target = Target::from_query(query).unwrap();
        assert_eq!(target.query().unwrap(), query);
        assert_eq!(
            target.inline_query().unwrap(),
            f["inline"].as_str().unwrap()
        );
        assert_eq!(
            Target::parse_text(f["inline"].as_str().unwrap(), 7).unwrap(),
            target
        );
        let launch = f["launch"].as_str().unwrap();
        assert_eq!(target.launch(512).unwrap().unwrap(), launch);
        assert_eq!(Target::from_launch(launch).unwrap(), target);
        assert_eq!(
            Target::from_url(&target.website_url(&origin).unwrap()).unwrap(),
            target
        );
    }
}
#[test]
fn standalone_gift_links_round_trip_with_optional_currency() {
    let origin = url::Url::parse("https://app.example/base/?old=1#stale").unwrap();
    for (currency, suffix) in [("GRAM", ""), ("XTR", "?currency=XTR")] {
        let target = Target::parse_text(&format!("MythMask-52692 {currency}"), 7).unwrap();
        let url = target.website_url(&origin).unwrap();
        assert_eq!(
            url.as_str(),
            format!("https://app.example/base/gift/MythMask-52692{suffix}")
        );
        assert_eq!(Target::from_url(&url).unwrap(), target);
    }
    let old = url::Url::parse("https://app.example/#gift=MythMask-52692&f=&currency=XTR").unwrap();
    assert_eq!(
        Target::from_url(&old).unwrap(),
        Target::parse_text("MythMask-52692 XTR", 7).unwrap()
    );
}
#[test]
fn legacy_market_gift_links_normalize_before_building_a_selection() {
    let target = Target::parse_text("Gift-123 XTR", 7).unwrap();
    let legacy = "market-bids__ci-unrelated__currency-XTR__gift-Gift-123";
    assert_eq!(Target::from_launch(legacy).unwrap(), target);
    let old =
        url::Url::parse("https://app.example/?gift=Gift-123&f=c%3Dunrelated&currency=XTR").unwrap();
    assert_eq!(Target::from_url(&old).unwrap(), target);
    assert_eq!(
        Target::parse_text("market f=c=unrelated gift=Gift-123 currency=XTR", 7).unwrap(),
        target
    );
    assert_eq!(
        target.launch(512).unwrap().as_deref(),
        Some("gift-Gift-123__currency-XTR")
    );
    assert!(Target::from_launch("market-asks__gift-Gift-1__gift-Gift-2").is_err());
}
#[test]
fn retired_launches_are_rejected() {
    for payload in [
        "t_dD1naWZ0JmdpZnQ9R2lmdC0x",
        "v_Y3VycmVuY3k9R1JBTQ",
        "p_dXNlcj03",
        "portfolio_7",
    ] {
        assert!(Target::from_launch(payload).is_err(), "{payload}");
    }
}

#[test]
fn readable_launches_reject_ambiguous_or_malformed_fields() {
    for payload in [
        "market-sales__ci-gift__c-MythMask",
        "market-sales__sort-identity",
        "market-bids__currency-GRAM__currency-XTR",
        "market-asks__b-Black_FF",
        "gift-Gift-1__c-MythMask",
        "portfolio-7__venue-fragment",
        "portfolio-7__n-1_7Cb-Black",
    ] {
        assert!(Target::from_launch(payload).is_err(), "{payload}");
    }
}
#[test]
fn complete_target_fallbacks_have_no_snapshot_or_expiry() {
    let mut selection = market_links::MarketSelection::from_query("collection=gift").unwrap();
    selection.filters.models = (0..300)
        .map(|i| format!("model-{i}").try_into().unwrap())
        .collect();
    let target = Target::Market { selection };
    let origin = url::Url::parse("https://app.example/").unwrap();
    assert!(target.launch(512).unwrap().is_none());
    let ShareDestination::Link { url } = target.share(Some(&origin)).unwrap() else {
        panic!()
    };
    assert_eq!(Target::from_url(&url).unwrap(), target);
    assert!(url.query().is_none());
    let bot = target.bot_url("gift_bot", Some(&origin)).unwrap();
    assert!(
        bot.query_pairs()
            .any(|(k, v)| k == "text" && Target::parse_text(&v, 1).ok().as_ref() == Some(&target))
    );
    assert!(target.bot_url("bad/name", Some(&origin)).is_err());
}
#[test]
fn navigation_targets_reject_versions_pagination_and_ambiguous_inputs() {
    for query in [
        "t=portfolio&user=7&version=abc",
        "t=portfolio&user=7&offset=30",
        "t=portfolio&user=7&limit=30",
        "t=portfolio&user=0",
        "t=portfolio&user=9007199254740992",
        "t=portfolio&user=7&user=8",
        "t=portfolio&user=7&f=m%3Dx",
        "t=portfolio&user=7&f=n%3D1..9",
        "t=unknown",
    ] {
        assert!(Target::from_query(query).is_err(), "{query}");
    }
}

#[test]
fn website_links_preserve_direct_overrides_and_read_telegram_launch_wrappers() {
    let launch =
        Target::from_query("t=portfolio&user=123&currency=GRAM&f=&sort=number_desc").unwrap();
    let mut url = url::Url::parse("https://app.example/").unwrap();
    url.query_pairs_mut()
        .append_pair("tgWebAppStartParam", &launch.launch(512).unwrap().unwrap())
        .append_pair("currency", "XTR");
    let Target::Portfolio { target } = Target::from_url(&url).unwrap() else {
        panic!()
    };
    assert_eq!(target.user_id.get(), 123);
    assert_eq!(target.currency_id.as_str(), "XTR");
    let url = url::Url::parse(
        "https://app.example/?collection=one&currency=XTR#f=c%3Dtwo%7Cb%3Dblack&currency=GRAM",
    )
    .unwrap();
    let Target::Market { selection } = Target::from_url(&url).unwrap() else {
        panic!()
    };
    assert_eq!(selection.filters.collection_id.unwrap().to_string(), "one");
    assert!(selection.filters.backdrops.is_empty());
    assert_eq!(selection.filters.currency_id.as_str(), "XTR");
    assert!(
        Target::from_url(&url::Url::parse("https://app.example/?f=&f=c%3Dgift").unwrap()).is_err()
    );
}

#[test]
fn shares_never_rely_on_telegram_truncating_a_large_draft() {
    let mut selection = market_links::MarketSelection::from_query("collection=gift").unwrap();
    selection.filters.models = (0..500)
        .map(|i| {
            format!("model-{i}-xxxxxxxxxxxxxxxxxxxx")
                .try_into()
                .unwrap()
        })
        .collect();
    let target = Target::Market { selection };
    let origin = url::Url::parse("https://app.example/").unwrap();
    assert!(target.share(Some(&origin)).is_err());
    let complete = target.website_url(&origin).unwrap();
    assert_eq!(Target::from_url(&complete).unwrap(), target);
}

#[test]
fn share_snapshot_fields_cannot_change_the_subject() {
    let target = serde_json::json!({"type":"portfolio","target":{"user_id":7,"currency_id":"GRAM","filters":{},"sort":"value_desc"}});
    assert!(serde_json::from_value::<Target>(target.clone()).is_ok());
    for (key, value) in [
        ("offset", serde_json::json!(30)),
        ("limit", serde_json::json!(30)),
        ("version", serde_json::json!("a".repeat(32))),
    ] {
        let mut invalid = target.clone();
        invalid["target"][key] = value;
        assert!(serde_json::from_value::<Target>(invalid).is_err());
    }
}

#[test]
fn readable_launch_limits_are_symmetric_and_capped() {
    let target = Target::from_query("t=market&f=c%3Dgift").unwrap();
    let launch = target.launch(512).unwrap().unwrap();
    assert_eq!(
        target.launch(launch.len()).unwrap().as_deref(),
        Some(launch.as_str())
    );
    assert!(target.launch(launch.len() - 1).unwrap().is_none());

    let mut selection = market_links::MarketSelection::from_query("collection=gift").unwrap();
    selection.filters.models = (0..100)
        .map(|i| format!("model-{i}").try_into().unwrap())
        .collect();
    let large = Target::Market { selection };
    assert!(large.launch(1024).unwrap().is_none());
}

#[test]
fn copied_bot_links_reject_ambiguous_destinations_and_keep_draft_targets() {
    let target = Target::parse_text("portfolio 123 XTR sort=number_desc", 7).unwrap();
    let url = target.bot_url("gift_bot", None).unwrap();
    assert_eq!(Target::from_bot_url(&url, 7).unwrap(), target);
    for query in [
        "start=one&start=two",
        "startapp=one&text=portfolio+123",
        "text=portfolio+123&text=portfolio+456",
    ] {
        let url = url::Url::parse(&format!("https://t.me/gift_bot?{query}")).unwrap();
        assert!(Target::from_bot_url(&url, 7).is_err());
    }
}

#[test]
fn readable_and_legacy_query_text_apply_the_same_alias_validation() {
    for text in [
        "market f=c=gift|b=@tg:42 currency=GRAM",
        "market f=c%3Dgift%7Cb%3D%40tg%3A42&currency=GRAM",
        "portfolio user=7&f=c%3Dgift%7Cb%3D%40partner%3A42&currency=GRAM",
    ] {
        assert!(Target::parse_text(text, 7).is_err(), "{text}");
    }
}

#[test]
fn merged_fields_keep_the_encoded_query_budget() {
    use market_links::{LinkError, MAX_SELECTION_BYTES};
    let text = format!("market f=b={}", "|".repeat(MAX_SELECTION_BYTES / 2));
    assert_eq!(Target::parse_text(&text, 1), Err(LinkError::TooLarge));
    let url = url::Url::parse(&format!(
        "https://app.example/?f=b={}",
        "|".repeat(MAX_SELECTION_BYTES / 2)
    ))
    .unwrap();
    assert_eq!(Target::from_url(&url), Err(LinkError::TooLarge));
    assert_eq!(
        Target::from_query(&"?".repeat(MAX_SELECTION_BYTES + 1)),
        Err(LinkError::TooLarge)
    );
}
