import { activityTabs, type ActivityTab } from "./model";

const tabs = Object.keys(activityTabs) as ActivityTab[];

export function ActivityToolbar({
  tab,
  highlights,
  status,
  list,
  onTab,
  onHighlights,
  onList,
}: {
  tab: ActivityTab | "Custom";
  highlights: boolean;
  status: string;
  list: boolean;
  onTab: (tab: ActivityTab) => void;
  onHighlights: () => void;
  onList: (list: boolean) => void;
}) {
  return (
    <div className="activity-tab-bar">
      <div
        className="segments activity-tabs"
        role="group"
        aria-label="Activity type"
      >
        {tabs.map((name) => (
          <button
            key={name}
            type="button"
            className={name === tab ? "active" : ""}
            aria-pressed={name === tab}
            onClick={() => {
              if (name !== tab) onTab(name);
            }}
          >
            {name}
            {name === tab && status === "Live" && (
              <span className="status live" aria-hidden="true" title="Live">
                <i />
              </span>
            )}
          </button>
        ))}
      </div>
      <div className="activity-actions">
        <button
          className="activity-highlights"
          type="button"
          aria-pressed={highlights}
          onClick={onHighlights}
          title={
            highlights ? "Include all matching events" : "Show highlights only"
          }
        >
          <svg viewBox="0 0 20 20" aria-hidden="true" fill="currentColor">
            <path d="M8 2.5C9.3 8 10.2 9 15.5 10.5 10.2 12 9.3 13 8 18.5 6.7 13 5.8 12 .5 10.5 5.8 9 6.7 8 8 2.5ZM15.5 0c.7 2.9 1.1 3.4 4 4.2-2.9.8-3.3 1.3-4 4.1-.7-2.8-1.1-3.3-4-4.1C14.4 3.4 14.8 2.9 15.5 0Z" />
          </svg>
          Highlights
        </button>
        <div
          className="segments activity-layout"
          role="group"
          aria-label="Feed layout"
        >
          {[false, true].map((rows) => {
            const name = rows ? "List view" : "Grid view";
            return (
              <button
                key={name}
                type="button"
                title={name}
                aria-label={name}
                className={list === rows ? "active" : ""}
                aria-pressed={list === rows}
                onClick={() => onList(rows)}
              >
                <svg viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                  {rows ? (
                    <path d="M2 3h3v3H2zM7 3h11v3H7zM2 9h3v3H2zM7 9h11v3H7zM2 15h3v3H2zM7 15h11v3H7z" />
                  ) : (
                    <path d="M2 2h7v7H2zM11 2h7v7h-7zM2 11h7v7H2zM11 11h7v7h-7z" />
                  )}
                </svg>
              </button>
            );
          })}
        </div>
      </div>
    </div>
  );
}

export function EmptyActivity({
  highlights,
  filtered,
  pending,
  reset,
}: {
  highlights: boolean;
  filtered: boolean;
  pending: boolean;
  reset: () => void;
}) {
  return (
    <div className="empty activity-empty" role="status">
      <svg
        width="104"
        height="80"
        viewBox="0 0 104 80"
        fill="none"
        aria-hidden="true"
      >
        <circle cx="52" cy="41" r="37" fill="var(--surface)" />
        <g stroke="var(--accent)" strokeWidth="2.5" strokeLinejoin="round">
          <path d="M30 37h44v28H30z" fill="var(--tint)" />
          <path d="M52 30C29 32 30 9 43 16c5 3 9 14 9 14Zm0 0C75 32 74 9 61 16c-5 3-9 14-9 14Z" />
          <rect
            x="26"
            y="29"
            width="52"
            height="11"
            rx="3"
            fill="var(--raised)"
          />
          <path d="M48 29h8v36h-8z" fill="var(--accent)" />
        </g>
        <path
          fill="var(--accent)"
          d="m12 18 2 6 6 2-6 2-2 6-2-6-6-2 6-2zm74-8 2 5 5 2-5 2-2 5-2-5-5-2 5-2zm5 36 1.5 4.5L97 52l-4.5 1.5L91 58l-1.5-4.5L85 52l4.5-1.5z"
        />
      </svg>
      <strong>
        {highlights ? "No highlights yet" : "No matching activity yet"}
      </strong>
      {!pending && <p>New events will appear here.</p>}
      {filtered && (
        <button type="button" onClick={reset}>
          Show all activity
        </button>
      )}
    </div>
  );
}
