import type {
  OrderValuationState,
  OrderValuation,
} from "../valuation/use-order-valuation";

/** The popup and compact estimate describe the same report and refresh attempt. */
export function ValuationStatus({
  state,
  detailed = false,
  valuation,
}: {
  state: OrderValuationState;
  valuation?: OrderValuation;
  detailed?: boolean;
}) {
  const { report, loading, error } = state;
  if (!report) return null;
  const failure = valuation?.refreshError || error;
  const evaluatedAt = valuation?.evaluatedAt ?? report.evaluated_at;
  return (
    <>
      {loading && detailed && (
        <p className="valuation-note" role="status">
          Refreshing estimate…
        </p>
      )}
      {failure && (
        <div className="valuation-note" role="alert">
          <p>{failure}</p>
          <p>
            {valuation?.strategy.purpose === "reference"
              ? "Previous value shown."
              : "Previous estimate shown."}
          </p>
        </div>
      )}
      {detailed && (
        <>
          <p className="valuation-note">
            Calculated{" "}
            <time dateTime={evaluatedAt}>
              {new Date(evaluatedAt).toLocaleTimeString([], {
                hour: "2-digit",
                minute: "2-digit",
              })}
            </time>
          </p>
          {valuation?.strategy.display.note && (
            <p className="valuation-note">{valuation.strategy.display.note}</p>
          )}
        </>
      )}
    </>
  );
}
