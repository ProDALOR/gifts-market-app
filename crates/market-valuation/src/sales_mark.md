# Sales-informed mark

This experimental estimate pairs the delayed Gift Floor with comparable confirmed sales in the same currency. Gift Floor remains the default estimate. The mark first looks for the same model, backdrop and symbol within 30 days. If that sample contains fewer than three distinct gifts, it checks the same model and backdrop. Each sample keeps the newest sale of each gift and reads at most 256 recent records. Execution and source observation times must precede the 60-second cutoff.

The sales estimate is a weighted median. Each seven-day step toward the most recent trades doubles their weight. The blend adds a share of the difference between the sales median and the floor to the floor. The share starts at 25% for three to four distinct gifts, 35% for five to seven, and 50% for eight or more. It halves for model and backdrop evidence without an exact symbol match, and halves again when the newest sale is older than seven days.

The result identifies the basis as blended, sales only, or floor only. The reported comparable count describes the sampled distinct gifts. Historical fiat prices are separate from this native currency calculation.
