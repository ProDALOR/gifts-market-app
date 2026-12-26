SELECT
    item_type_id AS collection_id,
    currency_id,
    executed_at_ms,
    venue_id,
    order_id,
    observed_at_ms,
    item_id AS gift_id,
    parent_order_id,
    nullIf(coalesce(nullIf(meta['url'], ''), nullIf(meta['listing_url'], ''),
        nullIf(meta['market_url'], ''), meta['link']), '') AS market_url,
    bitNot(toUInt64(toUnixTimestamp64Micro(now64(6)))) AS first_seen_version,
    nullIf(accurateCastOrNull(integers['tg.number'], 'UInt32'), 0) AS number,
    nullIf(options['tg.model'], '') AS model_id,
    nullIf(options['tg.backdrop'], '') AS backdrop_id,
    nullIf(options['tg.pattern'], '') AS pattern_id,
    price,
    toUInt32(quantity) AS units
FROM hub.executions
WHERE startsWith(item_type_id, 'tg.gift.')
    AND quantity BETWEEN 1 AND 4294967295 AND quantity = trunc(quantity)
