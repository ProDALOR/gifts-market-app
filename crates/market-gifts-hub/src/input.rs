//! Gift query inputs shared with the API and domain services.
pub use market_gifts::{
    BackdropRef, CatalogVersions, CollectionRef, GiftCriteriaInput, GiftFilters, GiftLookupInput,
    GiftOrderQuery, GiftTraitsInput, ModelRef, PatternRef,
};
pub type TraitSelection =
    market_gifts::TraitSelection<CollectionRef, ModelRef, BackdropRef, PatternRef>;

pub fn filters(v: market_gifts::ResolvedGiftFilters) -> GiftFilters {
    GiftFilters {
        collection_id: v.collection_id.map(Into::into),
        currency_id: v.currency_id,
        venue_id: v.venue_id,
        models: v.models.into_iter().map(Into::into).collect(),
        backdrops: v.backdrops.into_iter().map(Into::into).collect(),
        patterns: v.patterns.into_iter().map(Into::into).collect(),
        number: v.number,
        price: v.price,
    }
}
pub fn query(v: market_gifts::ResolvedGiftOrderQuery) -> GiftOrderQuery {
    let f = filters(v.filters.clone());
    v.map_filters(f)
}
