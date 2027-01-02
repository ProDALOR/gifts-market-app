import { useState, type FormEvent } from "react";
import { useNavigation, useSharedCurrency } from "../app/navigation";
import { Modal } from "../ui/modal";
import { BookmarkIcon, useGiftLibrary } from "./gift-shortcuts";
import { giftPagePath, giftSlugForLookup } from "../valuation/slug";
import "./gift-page.css";

export function GiftLookup({
  invalid,
  close,
}: {
  invalid?: boolean;
  close: () => void;
}) {
  const navigation = useNavigation();
  const [currency] = useSharedCurrency();
  const { library, update } = useGiftLibrary();
  const [input, setInput] = useState("");
  const [favorites, setFavorites] = useState(false);
  const [error, setError] = useState(
    invalid ? "That gift link is invalid." : "",
  );
  const entries = favorites ? library.favorites : library.recent;
  function open(slug: string) {
    if (navigation) navigation.openGift(slug);
    else
      location.assign(
        giftPagePath(slug) + "?" + new URLSearchParams({ currency }),
      );
  }
  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const slug = giftSlugForLookup(input, location.origin);
    if (!slug)
      return setError(
        "Enter a Telegram gift link or a slug such as MythMask-52692.",
      );
    open(slug);
  }
  async function paste() {
    try {
      const text = await navigator.clipboard.readText();
      setInput(text.length > 512 ? "" : text);
      setError(text.length > 512 ? "That gift link is too long." : "");
    } catch {
      setError("Paste the gift link into the field above.");
    }
  }
  return (
    <Modal
      className="detail gift-lookup"
      heading="Open a gift"
      label="Open a gift"
      close={close}
      closeLabel="Close gift lookup"
    >
      <form className="gift-link-form" onSubmit={submit}>
        <label htmlFor="gift-link-input">Telegram gift link or slug</label>
        <div className="gift-link-controls">
          <input
            id="gift-link-input"
            name="gift"
            inputMode="url"
            autoCapitalize="off"
            autoComplete="off"
            spellCheck={false}
            maxLength={512}
            placeholder="MythMask-52692"
            aria-invalid={!!error}
            aria-describedby={error ? "gift-link-error" : undefined}
            required
            value={input}
            onChange={(event) => {
              setInput(event.target.value);
              setError("");
            }}
          />
          <button type="button" onClick={paste}>
            Paste
          </button>
        </div>
        {error && (
          <p id="gift-link-error" role="alert">
            {error}
          </p>
        )}
        <button type="submit" className="primary">
          Open gift
        </button>
      </form>
      <div className="segments" role="group" aria-label="Saved gifts">
        {[false, true].map((saved) => (
          <button
            key={String(saved)}
            type="button"
            className={saved === favorites ? "active" : ""}
            aria-pressed={saved === favorites}
            onClick={() => setFavorites(saved)}
          >
            {saved ? "Favorites" : "Recently viewed"}
          </button>
        ))}
      </div>
      {entries.length ? (
        <ul className="gift-library">
          {entries.map((slug) => (
            <li key={slug}>
              <button type="button" onClick={() => open(slug)}>
                {slug.replace("-", " #")}
              </button>
              <button
                type="button"
                aria-label={"Remove " + slug + " from favorites"}
                title="Remove from favorites"
                hidden={!favorites}
                onClick={() => update("favorite", slug)}
              >
                <BookmarkIcon active />
              </button>
            </li>
          ))}
        </ul>
      ) : (
        <p className="gift-library-note">
          {favorites
            ? "Bookmark a gift in its preview to save it here."
            : "Gifts you open will appear here."}
        </p>
      )}
      {!favorites && !!entries.length && (
        <button
          className="gift-clear"
          type="button"
          onClick={() => update("clear")}
        >
          Clear recent gifts
        </button>
      )}
    </Modal>
  );
}
