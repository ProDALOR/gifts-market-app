use super::*;
use market_gifts::*;
use market_hub_protocol::wire as w;
use market_replica::{MetadataDependencies, MetadataRevision, ReadRevision};
use std::{collections::BTreeSet, sync::Mutex};
const KINDS: &[w::EntityKind] = &[
    w::EntityKind::ItemType,
    w::EntityKind::AttributeOption,
    w::EntityKind::Currency,
];
pub(crate) const METADATA_KEY_LIMIT: usize = 50_000;
#[derive(Clone)]
pub(crate) struct ReadDependencies(Arc<Dependencies>);
struct Dependencies {
    books: Vec<(w::ReadRequest, ReadRevision)>,
    metadata: MetadataDependencies,
    collections: Option<MetadataRevision>,
    checked: Mutex<MetadataRevision>,
    key_count: usize,
}
impl ReadDependencies {
    pub(crate) fn key_count(&self) -> usize {
        self.0.key_count
    }
}
impl ValuationSnapshot {
    /// Floor prices depend on book/catalog data; availability is projected separately.
    pub(crate) fn dependencies_data_current(
        &self,
        dependencies: &ReadDependencies,
    ) -> Result<bool> {
        self.check_cancelled()?;
        let deps = &dependencies.0;
        if !self.books_current(deps)? {
            return Ok(false);
        }
        let stamp = self.reader.metadata_revision(KINDS)?;
        if *deps.checked.lock().unwrap() == stamp {
            return Ok(true);
        }
        let matches = self.reader.metadata_matches_with(&deps.metadata, || {
            self.check_cancelled()
                .map_err(|e| tonic::Status::cancelled(e.to_string()))
        })?;
        if matches {
            *deps.checked.lock().unwrap() = stamp;
        }
        Ok(matches)
    }
    fn books_current(&self, deps: &Dependencies) -> Result<bool> {
        if let Some(expected) = &deps.collections
            && *expected != self.reader.metadata_revision(&[w::EntityKind::ItemType])?
        {
            return Ok(false);
        }
        for (request, expected) in &deps.books {
            self.check_cancelled()?;
            if !expected.same_data(&self.reader.read_revision(request)?) {
                return Ok(false);
            }
        }
        Ok(true)
    }
    pub(crate) fn dependencies(
        &self,
        scopes: impl IntoIterator<Item = BookScope>,
        currency: &CurrencyId,
        kinds: &[GiftTraitKind],
    ) -> Result<ReadDependencies> {
        self.dependencies_with_books(scopes, currency, kinds, true)
    }
    pub(crate) fn target_dependencies(
        &self,
        scopes: impl IntoIterator<Item = BookScope>,
        currency: &CurrencyId,
        lookup: Option<&market_gifts_hub::input::GiftLookupInput>,
    ) -> Result<ReadDependencies> {
        let scopes: Vec<_> = scopes.into_iter().collect();
        self.dependencies_with_books(
            scopes.clone(),
            currency,
            &[
                GiftTraitKind::Model,
                GiftTraitKind::Backdrop,
                GiftTraitKind::Pattern,
            ],
            false,
        )
        .and_then(|mut dependencies| {
            if lookup.is_some() {
                let deps = Arc::get_mut(&mut dependencies.0).expect("new dependencies");
                for scope in &scopes {
                    for mode in [w::OrderMode::Ask, w::OrderMode::Executed] {
                        let mut request = super::orders::request(scope);
                        let Some(w::selection::Source::Scope(selected)) = request
                            .selection
                            .as_mut()
                            .and_then(|selection| selection.source.as_mut())
                        else {
                            unreachable!("book scope")
                        };
                        selected.currency_id = None;
                        selected.modes = vec![mode as i32];
                        request.sort = w::ReadSort::Identity as i32;
                        let revision = self.reader.read_revision(&request)?;
                        deps.books.push((request, revision));
                    }
                }
            }
            if matches!(lookup, Some(GiftLookup::Slug(_))) {
                Arc::get_mut(&mut dependencies.0)
                    .expect("new dependencies")
                    .collections = Some(self.reader.metadata_revision(&[w::EntityKind::ItemType])?);
            }
            Ok(dependencies)
        })
    }
    fn dependencies_with_books(
        &self,
        scopes: impl IntoIterator<Item = BookScope>,
        currency: &CurrencyId,
        kinds: &[GiftTraitKind],
        include_books: bool,
    ) -> Result<ReadDependencies> {
        self.check_cancelled()?;
        let scopes = scopes.into_iter().collect::<BTreeSet<_>>();
        let mut keys = vec![w::Key {
            kind: w::EntityKind::Currency as i32,
            id: currency.to_string(),
            ..Default::default()
        }];
        let mut attributes = Vec::new();
        let mut books = Vec::new();
        for scope in scopes {
            self.check_cancelled()?;
            if include_books {
                let request = super::orders::request(&scope);
                let revision = self.reader.read_revision(&request)?;
                books.push((request, revision));
            }
            keys.push(w::Key {
                kind: w::EntityKind::ItemType as i32,
                id: scope.collection.to_string(),
                ..Default::default()
            });
            if !kinds.is_empty()
                && let Some(w::entity::Entity::ItemType(item)) =
                    self.entity(w::EntityKind::ItemType, &scope.collection)?
            {
                let rules = market_gifts_hub::CollectionChoices::new(&item)
                    .map_err(|e| Status::unavailable(e.to_string()))?;
                for &kind in kinds {
                    if let Some(ids) = rules.trait_option_ids(kind) {
                        keys.extend(ids.into_iter().map(|id| w::Key {
                            kind: w::EntityKind::AttributeOption as i32,
                            id,
                            ..Default::default()
                        }));
                    } else {
                        attributes.push(market_gifts_hub::trait_attribute(kind).into());
                    }
                }
            }
            if keys.len() > METADATA_KEY_LIMIT {
                return Err(Status::resource_exhausted(
                    "read dependency budget exceeded",
                ));
            }
        }
        Ok(ReadDependencies(Arc::new(Dependencies {
            books,
            key_count: keys.len(),
            metadata: self.reader.metadata_dependencies(keys, attributes)?,
            collections: None,
            checked: Mutex::new(self.reader.metadata_revision(KINDS)?),
        })))
    }
}
/// Opaque internal observation dependency; it never appears in public reports.
#[derive(Clone)]
pub(crate) struct OrderDependency {
    request: w::ReadRequest,
    revision: ReadRevision,
}
impl OrderDependency {
    pub(crate) fn matches(&self, request: &w::ReadRequest) -> bool {
        &self.request == request
    }
    pub(crate) fn current(&self, snapshot: &ValuationSnapshot) -> Result<bool> {
        snapshot.check_cancelled()?;
        Ok(self
            .revision
            .same_data(&snapshot.reader.read_revision(&self.request)?))
    }
}
impl ValuationSnapshot {
    pub(crate) fn order_dependency(&self, request: &w::ReadRequest) -> Result<OrderDependency> {
        let revision = self.reader.read_revision(request)?;
        Ok(OrderDependency {
            request: request.clone(),
            revision,
        })
    }
}
