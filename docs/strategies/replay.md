# Replay recorded ticks

`metten replay` runs one strategy, or every strategy in a folder, over a recording made with `--record`. It uses the same rules, fills and accounting as a paper run. A replay never proves live fills.

```
metten replay <strategy.json|folder> <settings.json> <recording.jsonl.gz|folder>
metten replay --markets <strategy.json|folder> <settings.json> <recording.jsonl.gz|folder>
metten replay --markets-file <new-file> <strategy.json|folder> <settings.json> <recording.jsonl.gz|folder>
```

The option comes first, before the three paths. Without one, the command prints each strategy's totals, and fails only if every strategy failed.

## One row for each market

- `--markets` prints the same report with the fields below added.
- `--markets-file <new-file>` writes that report to a file and shows none of it: the command prints only `done`, or an error, and leaves out the notes a replay otherwise prints on the way (a lost feed, a market not entered).

With either option the command fails if **any** strategy has an error. A strategy in the folder that the plain command would skip with a warning is then an error too, and nothing is replayed.

`<new-file>` must not exist yet; its folder must. The file gets its name only once it is complete and saved, so a replay that fails as a whole leaves no file there. A replay that is killed can leave `<new-file>.<numbers>.partial`, which can be deleted. If only some strategies fail, the file is written with their `error` and the command still fails. The folder must be on a file system with hard links, as Linux ones are.

### Added to the report

| Field | Meaning |
| --- | --- |
| `metten_version` | Version of the program that ran the replay. |
| `all_strategies_replayed` | `false` if any strategy has an `error`. That strategy has no rows. |
| `recording_files` | The recorded files used, in reading order: `name`, and `bytes` as the size when the replay opened it. What was added to a file later was not read. |
| `markets` | The rows: strategies in the order of `strategies`, each one's oldest market first. |

Check these before you use the rows: `all_strategies_replayed`, every strategy's `error`, `recording.incomplete_files` and `recording.skipped_corrupt_lines`. A whole file missing from the recording is not noticed ([#197](https://github.com/moultonpoint/metten/issues/197)), so check `recording_files` as well.

### Fields of a row

Every number is a whole JSON number. Money is in units of 10⁻⁸ US dollars: `125000000` is $1.25. They are the exact amounts the replay booked; nothing is rounded for the report.

| Field | Unit | Meaning |
| --- | --- | --- |
| `strategy_file` | | As in `strategies`. |
| `ticker` | | The Kalshi market. |
| `open_utc_ms` | UTC milliseconds since 1970 | The market's opening time. |
| `side` | | `yes` or `no`, the side bought; `null` if nothing was bought. |
| `contracts_bought` | contracts | All confirmed purchases, so a partial fill counts what was filled. |
| `contracts_sold` | contracts | Sold before settlement. |
| `cost_usd_1e8` | 10⁻⁸ USD | Paid for the contracts bought, **without** the fee. |
| `sale_proceeds_usd_1e8` | 10⁻⁸ USD | Received for the contracts sold, before the fee. |
| `fee_usd_1e8` | 10⁻⁸ USD | All fees of the market: buying and selling. |
| `realized_net_usd_1e8` | 10⁻⁸ USD | What the market adds to `settled_net_usd`, after fees; `null` if nothing was sold or settled. |
| `winning_side` | | `yes`, `no` or `unknown`. |

A contract held to settlement pays 100000000 if `winning_side` is `side`, and otherwise nothing. Once every contract is sold or settled, `realized_net_usd_1e8` is that payment plus the sale proceeds, less cost and fees.

- **Both sides:** this cannot happen. A strategy buys only one side of a market, so there is one row for each strategy and market.
- **Nothing bought:** each market that counts in `markets_seen` has a row. Without a purchase its contracts and money are 0.
- **Still open when the recording or the run ends:** `winning_side` is `unknown` and the unsold contracts are in no result. If some were sold, `realized_net_usd_1e8` covers only those, with their share of the cost and fee. If a run stops early, for example at its profit target, a later result in the recording still settles what it holds. The market it was watching when it stopped can have a row with nothing bought; later markets have none.
- **`unknown` is not only "no result recorded":** the replay keeps a winner only for contracts it settles. A market with nothing bought, or with everything sold early, always says `unknown`.

For each strategy the rows add up to its totals: the number of rows to `markets_seen`, `contracts_bought` to `filled_contracts`, `fee_usd_1e8` to `total_fees_usd`, and `realized_net_usd_1e8` to `settled_net_usd`.
