import { useEffect, useMemo, useState } from "react";
import { GiftLookup } from "./gift-lookup";
import {
  AppNavigation,
  AppLink,
  MarketLink,
  useNavigation,
  useSharedCurrency,
} from "../app/navigation";
import { AppHeader } from "../app/header";

import { useCollectionCatalog } from "../catalog/use-catalog";
import type { ValuationResponse } from "../market";
import { marketScopeSelection } from "../orderbook/attribute-market";
import { resolvedGiftSubject } from "../order-target";
import type { TelegramContext } from "../telegram";
import { CurrencyPicker } from "../ui/pickers";
import { ShareStatus, useSharing } from "../use-sharing";
import { FloorsProvider } from "../valuation/floors";

import { useOrderValuation } from "../valuation/use-order-valuation";
import { GiftDetailsView } from "./gift-details";

const currencies = ["GRAM", "XTR"];

export function GiftPage({
  context,
  slug,
  invalid,
}: {
  context: TelegramContext;
  slug?: string;
  invalid?: boolean;
}) {
  const navigation = useNavigation();
  const [currency, setCurrency] = useSharedCurrency();
  const close = () => {
    if (navigation?.route.index) history.back();
    else if (navigation) navigation.go("market", undefined, true);
    else location.assign("/");
  };
  return (
    <div className="workspace">
      <main className="market-shell orderbook gift-shell">
        <aside className="market-sidebar">
          <AppHeader
            context={context}
            currencies={currencies}
            currency={currency}
            changeCurrency={setCurrency}
          />
          <AppNavigation page="gift" />
        </aside>
        {slug ? (
          <GiftBySlug key={slug} context={context} slug={slug} close={close} />
        ) : (
          <GiftLookup invalid={invalid} close={close} />
        )}
      </main>
    </div>
  );
}

function GiftBySlug({
  close,
  context,
  slug,
}: {
  context: TelegramContext;
  slug: string;
  close: () => void;
}) {
  const navigation = useNavigation();
  const [currency, setCurrency] = useSharedCurrency();
  const state = useOrderValuation({ slug, currency });
  // Gift identity and artwork stay visible while the new currency is priced.
  const [known, setKnown] = useState<ValuationResponse["target"]>();
  const resolved = state.report?.target;
  useEffect(() => {
    if (resolved) setKnown(resolved);
  }, [resolved]);
  const subject = resolvedGiftSubject(resolved ?? known, currency);
  const collectionId = subject?.book.collection_id ?? "";
  const {
    item: collection,
    options,
    optionsError,
    retryOptions,
  } = useCollectionCatalog(collectionId);
  const fallbackName = slug
    .slice(0, slug.lastIndexOf("-"))
    .replace(/([a-z])([A-Z])/g, "$1 $2");
  const names = useMemo(
    () =>
      new Map(
        collectionId ? [[collectionId, collection?.name ?? fallbackName]] : [],
      ),
    [collectionId, collection?.name, fallbackName],
  );
  const sharing = useSharing(context, `${slug}:${currency}`);
  const changeCurrency = (currency: string) => {
    const url = new URL(location.href);
    url.searchParams.set("currency", currency);
    history.replaceState(history.state, "", url);
    setCurrency(currency);
    navigation?.rememberLocation();
  };
  return (
    <FloorsProvider
      currency={currency}
      collection={collectionId}
      order={subject}
    >
      <GiftDetailsView
        close={close}
        tools={
          <div className="gift-page-actions">
            <AppLink page="gift">Another gift</AppLink>
            <CurrencyPicker
              currencies={currencies}
              value={currency}
              change={changeCurrency}
            />
          </div>
        }
        marketAction={
          subject && (
            <MarketLink
              className="detail-link detail-market"
              selection={marketScopeSelection(subject.book, {}, "asks")}
            >
              Open Market
            </MarketLink>
          )
        }
        subject={subject}
        valuation={state}
        collectionId={collectionId}
        currency={currency}
        collectionName={fallbackName}
        options={options}
        names={names}
        collectionPreview={collection?.preview ?? undefined}
        slug={slug}
        notice={
          <>
            <ShareStatus sharing={sharing} />
            {optionsError && (
              <div className="notice" role="status">
                Gift artwork and traits are unavailable.
                <button onClick={retryOptions}>Retry</button>
              </div>
            )}
          </>
        }
        share={
          sharing.available
            ? (slug, currency_id) =>
                void sharing.share({ type: "gift", slug, currency_id })
            : undefined
        }
      />
    </FloorsProvider>
  );
}
