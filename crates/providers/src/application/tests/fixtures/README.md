Answers the fake servers give, in the services' own shape. Written on
2026-10-24 from the published schemas, not recorded live:

- `ipinfo.json`: ipinfo.io's `/json` answer, with a documentation IP
  (`192.0.2.1`) and Copenhagen's coordinates;
- `latest.json`, `forecast.json`: Electricity Maps v3 `CarbonIntensity` and
  forecast answers, from `https://api.electricitymaps.com/v3/openapi.json`.
  The forecast's datetimes are moved to the present by the tests.

`energy-charts-co2eq.json` is recorded live, from Energy-Charts'
`/co2eq?country=de` in November 2026. Its intervals are moved to the
present by the tests.

`ipinfo_gb.json` is `ipinfo.json` moved to Great Britain, with `postal` as
ipinfo gives it there: the outward code alone (`RG10`).

`neso/regional_postcode.json` is recorded live, from NESO's
`/regional/postcode/RG10` in December 2026: region 12, with its current
half-hour.

When a live test (`tests/live_*.rs`) fails on shape, re-record these from the
live answer, replacing any real IP and location with the ones above.
