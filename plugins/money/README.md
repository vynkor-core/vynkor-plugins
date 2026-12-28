# Money 0.1.0

Record spending and income, check monthly budgets and convert currencies or units.
Enable database for the private ledger. Only exchange rates use network.
Set MONEY_PLUGIN_CURRENCY (USD by default), MONEY_PLUGIN_TIMEZONE (system IANA
zone by default) and optionally MONEY_PLUGIN_RATES_BASE (defaults to the ledger
currency). Run `money_status` to check configuration.

## Everyday use

- `expense_add` accepts `{"amount":50000,"currency":"UZS","category":"taxi"}`.
  Use kind income for receipts. Amounts are positive decimal numbers or strings
  below 10^12 in major units. Stored and reported amounts are integer minor
  units. For example, 1 UZS is 100, 1 JPY is 1 and 1 KWD is 1000.
- `expense_list` returns newest first. Filter by exact category or search note
  and category with query. Offset starts at zero and limit defaults to 50
  (maximum 500). Use the returned id with `expense_update` and changed fields,
  `expense_delete` or `expense_restore`. Keep the id after deleting. Trash
  expires after 30 days and is purged on the next successful ledger operation.
- `expense_summary` accepts `{"period":"month","category":"food","group_by":"day"}`.
  Current local day, ISO week starting Monday, month (default) and year are
  supported. Explicit from_ms inclusive and to_ms exclusive select a Unix
  millisecond interval. Groups default to category. Totals separate expense
  and income by currency. With convert_to, approximate totals are decimal
  strings of minor units, rounded per source currency using one reference
  table. Missing rates leave the original summary intact.
- `budget_set` accepts `{"currency":"USD","category":"food","amount":"200"}`.
  Omit category for a currency-wide monthly cap. Zero removes the cap.
  `budget_status` shows current monthly spending and remaining allowance.

## CSV

Use `expense_import_csv` with a header row, for example

```json
{"data":"When;Cost;category\n27/12/2026;12,50;food","mapping":{"date":"When","amount":"Cost"},"date_format":"%d/%m/%Y"}
```

Supply amount and either at_ms or date (default %Y-%m-%d, local midnight).
Optional headers are currency, category, note and kind. Comma, semicolon and
tab delimiters are detected or can be specified. Quote decimal commas in a
comma-delimited file. Double embedded quotes inside quoted fields.
Preview first, then repeat with dry_run false. Exact matches on normalized
transaction fields within the file or active ledger are skipped.
`expense_export_csv` returns filtered CSV text. Formula-like cells receive a
leading apostrophe which remains on reimport.

## Conversions

`currency_convert` takes amount, from and to. `currency_rates` accepts base
and up to 30 symbols. Cite [ExchangeRate-API](https://www.exchangerate-api.com/)
and the returned date for these reference prices. Bank prices may differ.
Only the base code goes to the provider. Tables stay in memory until the next
update (at least one hour), subject to a seven-day age limit. Failed refreshes
mark usable cached results stale.

`unit_convert` takes value, from and to and works offline for length, mass,
temperature, volume, area, speed and data size.
