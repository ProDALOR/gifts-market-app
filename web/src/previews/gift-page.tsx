import { useEffect, useMemo, useState } from "react";
import type { FormEvent } from "react";
import {
  AppLink,
  MarketLink,
  useNavigation,
  useSharedCurrency,
} from "../app/navigation";
import { BrandMark } from "../brand/brand-mark";
import { CatalogResource } from "../catalog/resource";
import { collectionCatalog, collectionOptionsById } from "../market";
import type { CatalogOption, Collection, ValuationResponse } from "../market";
import { marketScopeSelection } from "../orderbook/attribute-market";
import { resolvedGiftSubject } from "../order-target";
import type { TelegramContext } from "../telegram";
import { CurrencyPicker } from "../ui/pickers";
import { ShareStatus, useSharing } from "../use-sharing";
import { FloorsProvider } from "../valuation/floors";
import { giftPagePath, giftSlugFromInput } from "../valuation/slug";
import { useOrderValuation } from "../valuation/use-order-valuation";
import { GiftDetailsView } from "./gift-details";
import "./gift-page.css";

const currencies = ["GRAM", "XTR"];
const emptyOptions: ReadonlyMap<string, CatalogOption> = new Map();

export function GiftPage({
  context,
  slug,
  invalid,
}: {
  context: TelegramContext;
  slug?: string;
  invalid?: boolean;
}) {
  return (
    <main className="gift-page">
      {slug ? (
        <GiftBySlug key={slug} context={context} slug={slug} />
      ) : (
        <>
          <header className="gift-page-header">
            <BrandMark />
            <AppLink className="detail-link detail-telegram" page="market">
              Market
            </AppLink>
          </header>
          <GiftLinkForm invalid={invalid} />
        </>
      )}
    </main>
  );
}

function GiftLinkForm({ invalid }: { invalid?: boolean }) {
  const navigation = useNavigation();
  const [currency] = useSharedCurrency();
  const [error, setError] = useState(
    invalid ? "That gift link is invalid." : "",
  );
  const open = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const input = String(new FormData(event.currentTarget).get("gift") ?? "");
    const slug = giftSlugFromInput(input);
    if (!slug) {
      setError(
        "Enter a Telegram gift link or a slug such as MythMask-52692.",
      );
      return;
    }
    if (navigation) navigation.openGift(slug);
    else
      location.assign(
        `${giftPagePath(slug)}?${new URLSearchParams({ currency })}`,
      );
  };
  return (
    <form className="gift-link-form" onSubmit={open}>
      <h1>Open a gift</h1>
      <label htmlFor="gift-link-input">Telegram gift link</label>
      <div className="gift-link-controls">
        <input
          id="gift-link-input"
          name="gift"
          inputMode="url"
          autoCapitalize="off"
          autoComplete="off"
          spellCheck={false}
          maxLength={512}
          placeholder="https://t.me/nft/MythMask-52692"
          aria-invalid={!!error}
          aria-describedby={error ? "gift-link-error" : undefined}
          onChange={() => setError("")}
          required
        />
        <button className="detail-link" type="submit">
          Open gift
        </button>
      </div>
      {error && (
        <p id="gift-link-error" role="alert">
          {error}
        </p>
      )}
    </form>
  );
}

function GiftBySlug({
  context,
  slug,
}: {
  context: TelegramContext;
  slug: string;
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
  const { collection, options, error, retry } = useGiftCatalog(collectionId);
  const fallbackName = slug.slice(0, slug.lastIndexOf("-"));
  const names = useMemo(
    () =>
      new Map(
        collectionId
          ? [[collectionId, collection?.name ?? fallbackName]]
          : [],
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
    <>
      <header className="gift-page-header">
        <AppLink page="gift" className="detail-link detail-telegram">
          Another gift
        </AppLink>
        <div className="gift-page-actions">
          <CurrencyPicker
            currencies={currencies}
            value={currency}
            change={changeCurrency}
          />
          {subject ? (
            <MarketLink
              className="detail-link detail-telegram"
              selection={marketScopeSelection(subject.book, {}, "asks")}
            >
              Open Market
            </MarketLink>
          ) : (
            <AppLink className="detail-link detail-telegram" page="market">
              Open Market
            </AppLink>
          )}
        </div>
      </header>
      <ShareStatus sharing={sharing} />
      <FloorsProvider
        currency={currency}
        collection={collectionId}
        order={subject}
      >
        <GiftDetailsView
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
            error && (
              <div className="notice" role="status">
                Gift artwork and traits are unavailable.
                <button onClick={retry}>Retry</button>
              </div>
            )
          }
          share={
            sharing.available
              ? (slug, currency_id) =>
                  void sharing.share({ type: "gift", slug, currency_id })
              : undefined
          }
        />
      </FloorsProvider>
    </>
  );
}

/** Scope catalog work to the resolved gift without starting the market directory. */
function useGiftCatalog(id: string) {
  const [catalog, setCatalog] = useState<{
    id: string;
    value?: {
      collection: Collection;
      options: ReadonlyMap<string, CatalogOption>;
    };
    error: string;
    retry: () => void;
  }>();
  useEffect(() => {
    if (!id) return;
    const resource = new CatalogResource(
      async (signal) => {
        const page = await collectionCatalog(id, signal);
        return {
          collection: page.collection,
          options: collectionOptionsById(page),
        };
      },
      () =>
        setCatalog({
          id,
          value: resource.value,
          error: resource.error,
          retry: () => resource.reload(),
        }),
      () => {},
      Math.random,
    );
    resource.activate(true);
    return () => resource.dispose();
  }, [id]);
  const current = catalog?.id === id ? catalog : undefined;
  return {
    collection: current?.value?.collection,
    options: current?.value?.options ?? emptyOptions,
    error: current?.error,
    retry: current?.retry,
  };
}
