# Import and export

Exchanges do not always hand over their whole history, and a history is worth keeping outside the app. **Import** fills the gaps from a CSV file; **Export** writes the ledger out as one.

## Import

**Import** on the Tracker bar opens a dialog with a drop zone. Drop the file, or click to choose it — the import starts as soon as the file is picked. The format is read from the file's header row, so there is nothing to choose: Deltabadger, KuCoin and Binance CSV files are recognised, and any other file is refused. On an empty Tracker, drop the file anywhere on the window. Duplicates are skipped, so importing the same file twice changes nothing, and a file the reader cannot make sense of is refused rather than half-imported. An import is attached to an exchange account: a Deltabadger CSV goes to the accounts its rows name, which must already be in the app (see [API keys](21-supported-exchanges.md#api-keys)); a Binance or KuCoin export with no account to go to makes one for it.

**Deltabadger CSV** is the app's own format, the same file **Export** writes. Every row names its exchange, so one file can carry several accounts; rows for an exchange you have not connected are left out; if nothing else in the file was new, the dialog lists them: **No account connected for: …**.

| Column | Value |
|---|---|
| `date` | Time in UTC, e.g. `2024-03-01T14:05:00Z` |
| `type` | One of `buy`, `sell`, `swap_in`, `swap_out`, `deposit`, `withdrawal`, `staking_reward`, `lending_interest`, `airdrop`, `mining`, `fee`, `other_income`, `lost`, `withholding_tax`, `return_of_capital`, `adjustment`, `unsupported_activity` |
| `base_currency`, `base_amount` | The asset and quantity that moved |
| `quote_currency`, `quote_amount` | What was paid or received for it, if any |
| `fee_currency`, `fee_amount` | The fee, if any |
| `exchange` | The exchange identifier as it appears in an export, e.g. `binance`, `kraken` |
| `tx_id` | The exchange's own id, used to recognise the row on re-import; a row without one is matched on exchange, type, asset, amount and time |
| `group_id` | Ties the two legs of a swap together |
| `description` | Free text |

A row with an unknown `type` is skipped, and listed when nothing else was imported: **Not imported, unknown operations: …**.

**Binance CSV** reads the transaction history Binance exports from its own site, which reaches further back than the Tracker can fetch through the API. Upload it under the name Binance gave it: the rows carry no time zone, and the file name does — a renamed file is refused. Trades, converts, dust sweeps, deposits, withdrawals, rewards and interest are recognised; moves between your own Binance wallets are ignored on purpose; anything else is listed as unknown. If both Binance and Binance.US are connected, the dialog asks which account the file belongs to.

**KuCoin CSV** reads KuCoin's **Account History** export, which reaches back to the account's first day; the API reaches about a year. To export it:

1. On KuCoin, open **Orders → Export**.
2. **Type:** only **Account History → Funding Account**. **Time:** from the earliest date to today.
3. Untick **Includes Sub-Accounts**, choose **.csv** and confirm. If KuCoin asks you to pick one type, keep **Funding Account** and confirm.
4. Do the same for **Trading Account**.
5. KuCoin emails you when the files are ready. Import both, one at a time.

Margin accounts need an export only if you traded on margin; KuCoin's other exports (orders, trades, deposits) are not read.

When rows land, the dialog closes and the page reloads with **Imported N transactions.** If every row was already present it says so instead.

## Export

**Export** downloads `deltabadger-transactions-<date>.csv` with the columns above, oldest row first. It follows the exchange filter and the two date pickers under the record, and it is never limited to the rows shown on the page.

The same export is available from the **Tax Report** button: in the **Generate Report** dialog choose **All**, set **From** and **To**, and press **Download**. Without market data that dialog asks for a CoinGecko API key instead (see [Market data](26-market-data.md)); use **Export** on the bar. The rest of the dialog is described under [Crypto tax report](19-crypto-tax-report.md).

> **Over the API:** account transactions export as CSV from a script or an AI client — see [REST API](23-rest-api.md#transactions-and-tracker) and [MCP server](22-mcp-server.md#tax--reporting).
